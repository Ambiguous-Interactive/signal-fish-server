------------------------- MODULE DeliveryContractTrace -------------------------
(***************************************************************************)
(* Executable trace refinement for the reliable, single-FIFO              *)
(* delivery contract. GeneratedDeliveryContractTrace.tla supplies one or  *)
(* more JSONL-derived traces. TLC chooses a trace in Init and replays only *)
(* its next named action. If that action's guard is false, TNext is false  *)
(* and TLC reports a deadlock with traceId and i in the state: the exact   *)
(* implementation <-> specification divergence.                           *)
(*                                                                         *)
(* The WriterStart/CloseFlushStart projection is deliberately more        *)
(* concrete than DeliveryContract.tla: the real socket task removes an    *)
(* item from queue capacity before its write future resolves. The item    *)
(* remains accountable in inFlight until a matching drain completes or   *)
(* CloseFinish abandons it with the connection. inFlightPhase prevents a  *)
(* hostile trace from relabeling a live drain as a close-flush drain.      *)
(*                                                                         *)
(* A live write can coalesce queued items (#1928): WriterFeed appends the *)
(* queue head to inFlight while the write is still feeding, up to         *)
(* MaxBatch items. The write's one flush then drains them in FIFO order,  *)
(* one WriterDrain each. The first drain moves the phase to LiveDrain, so *)
(* the write takes no more items. A close flush still writes one item.    *)
(* Like WriterStart, WriterFeed needs an Open connection, as the abstract *)
(* DeliveryContract.tla dequeues only while Open. This deliberately       *)
(* differs from ConnectionTeardown.tla's WriteFeed: a write in progress   *)
(* can feed an item after another task requests the close, and the       *)
(* recorder must report that schedule Unsupported, as it does for a live  *)
(* WriterStart after a close request.                                     *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets, GeneratedDeliveryContractTrace

CONSTANT TraceActionBug
ASSUME TraceActionBug \in BOOLEAN

VARIABLES traceId, i, queue, inFlight, inFlightPhase, senderState, sent,
          written, dropped, chClosed, queueOpen, connState, closeReason

vars == <<traceId, i, queue, inFlight, inFlightPhase, senderState, sent,
          written, dropped, chClosed, queueOpen, connState, closeReason>>

\* MAX_COALESCED_FRAMES in src/websocket/sending.rs.
MaxBatch == 16

Senders == TraceSenders[traceId]
QueueCapacity == TraceCapacity[traceId]
CurrentTrace == Traces[traceId]
Occ(items, s) == Len(SelectSeq(items, LAMBDA e: e = s))
CanSend(s) == senderState[s] = "Idle" /\ sent[s] = 0

Init ==
    /\ traceId \in TraceIds
    /\ i = 1
    /\ queue = <<>>
    /\ inFlight = <<>>
    /\ inFlightPhase = "None"
    /\ senderState = [s \in Senders |-> "Idle"]
    /\ sent = [s \in Senders |-> 0]
    /\ written = [s \in Senders |-> 0]
    /\ dropped = [s \in Senders |-> 0]
    /\ chClosed = [s \in Senders |-> 0]
    /\ queueOpen = TRUE
    /\ connState = "Open"
    /\ closeReason = "None"

RequestClose(reason) ==
    closeReason' = IF closeReason = "None" THEN reason ELSE closeReason

SendFast(s) ==
    /\ s \in Senders /\ CanSend(s)
    /\ queueOpen
    /\ Len(queue) < QueueCapacity
    /\ queue' = Append(queue, s)
    /\ sent' = [sent EXCEPT ![s] = 1]
    /\ UNCHANGED <<inFlight, inFlightPhase, senderState, written, dropped, chClosed,
                    queueOpen, connState, closeReason>>

SendFull(s) ==
    /\ s \in Senders /\ CanSend(s)
    /\ queueOpen
    /\ Len(queue) = QueueCapacity
    /\ sent' = [sent EXCEPT ![s] = 1]
    /\ senderState' = [senderState EXCEPT ![s] = "Parked"]
    /\ UNCHANGED <<queue, inFlight, inFlightPhase, written, dropped, chClosed,
                    queueOpen, connState, closeReason>>

SendChannelClosed(s) ==
    /\ s \in Senders /\ CanSend(s)
    /\ ~queueOpen
    /\ sent' = [sent EXCEPT ![s] = 1]
    /\ chClosed' = [chClosed EXCEPT ![s] = 1]
    /\ UNCHANGED <<queue, inFlight, inFlightPhase, senderState, written, dropped,
                    queueOpen, connState, closeReason>>

ParkedEnqueue(s) ==
    /\ s \in Senders /\ senderState[s] = "Parked"
    /\ queueOpen
    /\ Len(queue) < QueueCapacity
    /\ queue' = Append(queue, s)
    /\ senderState' = [senderState EXCEPT ![s] = "Idle"]
    /\ UNCHANGED <<inFlight, inFlightPhase, sent, written, dropped, chClosed,
                    queueOpen, connState, closeReason>>

ParkedChannelClosed(s) ==
    /\ s \in Senders /\ senderState[s] = "Parked"
    /\ ~queueOpen
    /\ chClosed' = [chClosed EXCEPT ![s] = @ + 1]
    /\ senderState' = [senderState EXCEPT ![s] = "Idle"]
    /\ UNCHANGED <<queue, inFlight, inFlightPhase, sent, written, dropped,
                    queueOpen, connState, closeReason>>

GraceExpired(s) ==
    /\ s \in Senders /\ senderState[s] = "Parked"
    /\ queueOpen
    /\ dropped' = [dropped EXCEPT ![s] = @ + 1]
    /\ senderState' = [senderState EXCEPT ![s] = "Idle"]
    /\ connState' = "CloseRequested"
    /\ RequestClose("SlowConsumer")
    /\ UNCHANGED <<queue, inFlight, inFlightPhase, sent, written, chClosed, queueOpen>>

LifecycleClose ==
    /\ connState = "Open"
    /\ connState' = "CloseRequested"
    /\ RequestClose("Lifecycle")
    /\ UNCHANGED <<queue, inFlight, inFlightPhase, senderState, sent, written, dropped,
                    chClosed, queueOpen>>

\* The send task's finalizer records QueueClose, and the same task records a
\* write's drains with no await between them, so no QueueClose can fall
\* between two drains of one write.
QueueClose ==
    /\ connState = "CloseRequested" /\ queueOpen
    /\ inFlightPhase # "LiveDrain"
    /\ queueOpen' = FALSE
    /\ UNCHANGED <<queue, inFlight, inFlightPhase, senderState, sent, written, dropped,
                    chClosed, connState, closeReason>>

WriterStart(s) ==
    /\ connState = "Open" /\ inFlight = <<>> /\ queue # <<>>
    /\ s = Head(queue)
    /\ inFlight' = <<Head(queue)>>
    /\ inFlightPhase' = "Live"
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<senderState, sent, written, dropped, chClosed,
                    queueOpen, connState, closeReason>>

WriterFeed(s) ==
    /\ connState = "Open" /\ inFlightPhase = "Live" /\ queue # <<>>
    /\ Len(inFlight) < MaxBatch
    /\ s = Head(queue)
    /\ inFlight' = Append(inFlight, Head(queue))
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<inFlightPhase, senderState, sent, written, dropped, chClosed,
                    queueOpen, connState, closeReason>>

WriterDrain(s) ==
    /\ connState \in {"Open", "CloseRequested"} /\ queueOpen
    /\ inFlight # <<>> /\ inFlightPhase \in {"Live", "LiveDrain"}
    /\ s = Head(inFlight)
    /\ written' = [written EXCEPT ![Head(inFlight)] = @ + 1]
    /\ inFlight' = Tail(inFlight)
    /\ inFlightPhase' = IF Len(inFlight) = 1 THEN "None" ELSE "LiveDrain"
    /\ UNCHANGED <<queue, senderState, sent, dropped, chClosed,
                    queueOpen, connState, closeReason>>

CloseFlushStart(s) ==
    /\ connState = "CloseRequested" /\ closeReason = "Lifecycle"
    /\ ~queueOpen /\ inFlight = <<>> /\ queue # <<>>
    /\ s = Head(queue)
    /\ inFlight' = <<Head(queue)>>
    /\ inFlightPhase' = "CloseFlush"
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<senderState, sent, written, dropped, chClosed,
                    queueOpen, connState, closeReason>>

CloseFlushDrain(s) ==
    /\ connState = "CloseRequested" /\ closeReason = "Lifecycle"
    /\ ~queueOpen /\ inFlight # <<>> /\ inFlightPhase = "CloseFlush"
    /\ s = Head(inFlight)
    /\ written' = [written EXCEPT ![Head(inFlight)] = @ + 1]
    /\ inFlight' = <<>>
    /\ inFlightPhase' = "None"
    /\ UNCHANGED <<queue, senderState, sent, dropped, chClosed,
                    queueOpen, connState, closeReason>>

CloseFinish ==
    /\ connState = "CloseRequested" /\ ~queueOpen
    /\ connState' = "Closed"
    /\ dropped' = [s \in Senders |->
                      dropped[s] + Occ(queue, s) + Occ(inFlight, s)]
    /\ queue' = <<>> /\ inFlight' = <<>> /\ inFlightPhase' = "None"
    /\ UNCHANGED <<senderState, sent, written, chClosed, queueOpen, closeReason>>

EventAction(event) ==
    IF TraceActionBug /\ i = 1 THEN "WriterDrain" ELSE event.action

Replay(event) ==
    CASE EventAction(event) = "SendFast" -> SendFast(event.sender)
      [] EventAction(event) = "SendFull" -> SendFull(event.sender)
      [] EventAction(event) = "ParkedEnqueue" -> ParkedEnqueue(event.sender)
      [] EventAction(event) = "GraceExpired" -> GraceExpired(event.sender)
      [] EventAction(event) = "SendChannelClosed" -> SendChannelClosed(event.sender)
      [] EventAction(event) = "ParkedChannelClosed" -> ParkedChannelClosed(event.sender)
      [] EventAction(event) = "LifecycleClose" -> LifecycleClose
      [] EventAction(event) = "QueueClose" -> QueueClose
      [] EventAction(event) = "WriterStart" -> WriterStart(event.sender)
      [] EventAction(event) = "WriterFeed" -> WriterFeed(event.sender)
      [] EventAction(event) = "WriterDrain" -> WriterDrain(event.sender)
      [] EventAction(event) = "CloseFlushStart" -> CloseFlushStart(event.sender)
      [] EventAction(event) = "CloseFlushDrain" -> CloseFlushDrain(event.sender)
      [] EventAction(event) = "CloseFinish" -> CloseFinish

TNext ==
    IF i <= Len(CurrentTrace)
    THEN /\ Replay(CurrentTrace[i])
         /\ i' = i + 1
         /\ UNCHANGED traceId
    ELSE UNCHANGED vars

TraceSpec == Init /\ [][TNext]_vars

TypeOK ==
    /\ traceId \in TraceIds /\ i \in 1..(Len(CurrentTrace) + 1)
    /\ queue \in Seq(Senders) /\ Len(queue) <= QueueCapacity
    /\ inFlight \in Seq(Senders) /\ Len(inFlight) <= MaxBatch
    /\ inFlightPhase \in {"None", "Live", "LiveDrain", "CloseFlush"}
    /\ (inFlight = <<>>) = (inFlightPhase = "None")
    /\ (inFlightPhase = "CloseFlush") => Len(inFlight) = 1
    /\ senderState \in [Senders -> {"Idle", "Parked"}]
    /\ sent \in [Senders -> 0..1]
    /\ written \in [Senders -> 0..1]
    /\ dropped \in [Senders -> 0..1]
    /\ chClosed \in [Senders -> 0..1]
    /\ queueOpen \in BOOLEAN
    /\ connState \in {"Open", "CloseRequested", "Closed"}
    /\ closeReason \in {"None", "SlowConsumer", "Lifecycle"}

Conservation ==
    \A s \in Senders :
        sent[s] = Occ(queue, s) + Occ(inFlight, s) + written[s] +
                  dropped[s] + chClosed[s] +
                  (IF senderState[s] = "Parked" THEN 1 ELSE 0)

NoSilentLoss ==
    (\E s \in Senders : dropped[s] > 0) =>
        /\ connState \in {"CloseRequested", "Closed"}
        /\ closeReason # "None"

ClosedQueueEmpty ==
    (connState = "Closed") => queue = <<>> /\ inFlight = <<>>

=============================================================================
