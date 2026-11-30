import { ExchangeLedger, run } from './orchestrator.js';
import { EXIT_CRITERIA_UNMET, type RunConfig } from '../shared/types.js';
function assert(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}
// Regressions #1011/#1027/#1029/#1033/#1066: admit timely receipts across physical timeout.
// Regression #1099: admitted gameplay payloads survive physical timeout, with or without exchange.
// Regression #1073, audit #853/#889: raw arrival owns the cutoff across UTF-8 decoding.
for (const [scenario, timerOrder, p2pTimeoutSecs, cutoff, exchange] of (
  [
    'fallback',
    'paid',
    'missing-reliable',
    'missing-unreliable',
    'live-sent-reliable',
    'live-sent-unreliable',
    'late-sent-reliable',
    'late-sent-unreliable',
    'late-received-reliable',
    'late-received-unreliable',
    'queued-decoded-text-reliable',
    'queued-decoded-text-unreliable',
    'queued-decoded-binary-reliable',
    'queued-decoded-binary-unreliable',
    'queued-received-reliable',
    'queued-received-unreliable',
    'queued-expired-reliable',
    'queued-expired-unreliable',
    'queued-expired-late-reliable',
    'queued-expired-late-unreliable',
    'queued-replanned-reliable',
    'queued-replanned-unreliable',
    'queued-retired-reliable',
    'queued-retired-unreliable',
    'recovered-received-reliable',
    'recovered-received-unreliable',
    'recovered-sent-reliable',
    'recovered-sent-unreliable',
    'live-received-reliable',
    'live-received-unreliable',
    'linger-received-reliable',
    'linger-received-unreliable',
    'linger-sent-reliable',
    'linger-sent-unreliable',
    'linger-replacement-sent-reliable',
    'linger-replacement-sent-unreliable',
    'linger-queued-received-reliable',
    'linger-queued-received-unreliable',
    'answered',
  ] as const
).flatMap((scenario) =>
  (scenario === 'answered' ||
  scenario.startsWith('queued-') ||
  scenario.startsWith('linger-') ||
  scenario.startsWith('live-') ||
  scenario.startsWith('late-') ||
  scenario.startsWith('recovered-')
    ? (['room-first'] as const)
    : (['room-first', 'peer-first'] as const)
  ).flatMap((timerOrder) =>
    [0, 15].flatMap((p2pTimeoutSecs) =>
      (scenario.startsWith('linger-')
        ? [1449, 1450, 1451]
        : scenario.startsWith('queued-decoded-')
          ? [1099, 1100, 1101]
          : scenario.startsWith('late-')
            ? [1100, 1101]
            : [1100]
      ).flatMap((cutoff) =>
        (scenario === 'queued-expired-reliable' || scenario === 'queued-expired-unreliable'
          ? [true, false]
          : [true]
        ).map((exchange) => [scenario, timerOrder, p2pTimeoutSecs, cutoff, exchange] as const),
      ),
    ),
  ),
)) {
  const originalError = console.error;
  const diagnostics: string[] = [];
  const linger = scenario.startsWith('linger-');
  const replacementLinger = scenario.startsWith('linger-replacement-');
  let successReleased = false;
  let freshExchange = false;
  const latePeer = '00000000-0000-0000-0000-000000000003';
  const live =
    linger ||
    scenario.startsWith('queued-') ||
    scenario.startsWith('live-') ||
    scenario.startsWith('late-') ||
    scenario.startsWith('recovered-');
  const unpaid =
    scenario.startsWith('missing-') || (live && !scenario.startsWith('recovered-'));
  const sendAttempts: { label: string; at: number }[] = [];
  const originalPc = globalThis.RTCPeerConnection;
  const originalSocket = globalThis.WebSocket;
  const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  const originalNow = performance.now;
  const originalEncodeInto = TextEncoder.prototype.encodeInto;
  const originalDecode = TextDecoder.prototype.decode;
  const originalSetTimeout = globalThis.setTimeout;
  const originalClearTimeout = globalThis.clearTimeout;
  const me = '00000000-0000-0000-0000-000000000001';
  const peer = '00000000-0000-0000-0000-000000000002';
  const events: Record<string, unknown>[] = [];
  const transportStatuses: boolean[] = [];
  let cutoffOnAnswer = false;
  let holdOutput = false;
  let outputHeld = false;
  let releaseOutput!: () => void;
  let holdReceiptOutput = false;
  let receiptOutputHeld = false;
  let releaseReceiptOutput!: () => void;
  const receiptOutputReady = new Promise<void>((resolve) => {
    releaseReceiptOutput = resolve;
  });
  const outputReady = new Promise<void>((resolve) => {
    releaseOutput = resolve;
  });
  const channels: Channel[] = [];
  const timers = new Map<number, { at: number; callback: () => void }>();
  let timerId = 0;
  let now = 100;
  let socket!: Socket;
  let connection!: Connection;
  let release!: () => void;
  const held = new Promise<void>((resolve) => {
    release = resolve;
  });
  const turn = () => new Promise<void>((resolve) => originalSetTimeout(resolve, 0));
  let running: Promise<number> | undefined;
  let result: number | undefined;
  class Channel {
    readyState = 'connecting';
    bufferedAmount = 0;
    maxPacketLifeTime = null;
    readonly ordered: boolean;
    readonly maxRetransmits: number | null;
    onopen: (() => void) | null = null;
    onmessage: ((event: { data: string | ArrayBuffer }) => void) | null = null;
    constructor(readonly label: string) {
      channels.push(this);
      this.ordered = label === 'reliable';
      this.maxRetransmits = this.ordered ? null : 0;
    }
    send() {
      sendAttempts.push({ label: this.label, at: now });
      if (
        scenario === `live-sent-${this.label}` ||
        (freshExchange &&
          scenario.includes('sent-') &&
          scenario.endsWith(`-${this.label}`) &&
          now < cutoff) ||
        (scenario === `late-sent-${this.label}` && now < 1100) ||
        (scenario === `recovered-sent-${this.label}` && now < 500)
      )
        throw new Error('not ready');
    }
    close() {
      this.readyState = 'closed';
    }
  }
  class Transport extends EventTarget {
    state = 'connected';
    transition(state: string): void {
      this.state = state;
      this.dispatchEvent(new Event('statechange'));
    }
  }
  class Connection {
    closed = false;
    connectionState = 'connected';
    signalingState = 'stable';
    iceConnectionState = 'connected';
    iceGatheringState = 'complete';
    sctp = Object.assign(new Transport(), { transport: new Transport() });
    ondatachannel: ((event: { channel: Channel }) => void) | null = null;
    constructor() {
      connection = this;
    }
    createDataChannel(label: string) {
      return new Channel(label);
    }
    async createOffer() {
      await held;
      return { type: 'offer', sdp: 'offer' };
    }
    async setRemoteDescription() {}
    async createAnswer() {
      return { type: 'answer', sdp: 'answer' };
    }
    async setLocalDescription() {}
    async addIceCandidate() {
      await held;
    }
    close() {
      this.closed = true;
    }
  }
  class Socket {
    static OPEN = 1;
    readyState = 1;
    bufferedAmount = 0;
    onopen: (() => void) | null = null;
    onclose: (() => void) | null = null;
    onmessage: ((event: { data: string }) => void) | null = null;
    constructor() {
      socket = this;
      queueMicrotask(() => this.onopen?.());
    }
    deliver(type: string, data: Record<string, unknown> = {}) {
      this.onmessage?.({ data: JSON.stringify({ type, data }) });
    }
    send(line: string) {
      const frame = JSON.parse(line) as {
        type: string;
        data: { connected?: boolean; signal?: { Answer?: string } };
      };
      const { type } = frame;
      if (type === 'TransportStatus') transportStatuses.push(frame.data.connected === true);
      // Observe the Answer after awaitPeerOperation has returned and cancelled
      // its timer, while the enclosing peer-task finalizer is still pending.
      if (type === 'Signal' && frame.data.signal?.Answer && cutoffOnAnswer) {
        now = 1100;
        [...timers.values()].at(-1)?.callback();
      }
      if (type === 'Authenticate')
        queueMicrotask(() => {
          this.deliver('Authenticated');
          this.deliver('ProtocolInfo', { protocol_version: 3 });
        });
      if (type === 'JoinRoom')
        queueMicrotask(() => {
          this.deliver('RoomJoined', {
            player_id: me,
            room_id: me,
            room_code: 'TEST',
            lobby_state: 'finalized',
            ready_players: [],
            current_players: (linger ? [me, peer, latePeer] : [me, peer]).map((id) => ({
              id,
              epoch: 1,
              seq: 0,
            })),
          });
          this.deliver('SessionPlan', {
            generation: me,
            topology: 'mesh',
            transport: 'webrtc',
            fallback: 'relay',
            ice_servers: [],
            peers: [{ player_id: peer, initiate: scenario === 'fallback' }],
          });
          this.deliver('PeerTransportStatus', {
            peer_id: peer,
            transport: 'webrtc',
            connected: true,
          });
        });
    }
    close() {
      this.readyState = 3;
    }
  }
  try {
    console.error = (...args: unknown[]) => diagnostics.push(args.map(String).join(' '));
    globalThis.RTCPeerConnection = Connection as unknown as typeof RTCPeerConnection;
    globalThis.WebSocket = Socket as unknown as typeof WebSocket;
    Object.defineProperty(globalThis, 'window', {
      configurable: true,
      value: {
        __sf_success_released: async () => successReleased,
        __sf_emit: (line: string) => {
          const event = JSON.parse(line);
          events.push(event);
          if (holdReceiptOutput && event['event'] === 'channel_message') {
            receiptOutputHeld = true;
            return receiptOutputReady;
          }
          if (holdOutput && event['event'] === 'channel_message') {
            outputHeld = true;
            return outputReady;
          }
        },
      },
    });
    performance.now = () => now;
    globalThis.setTimeout = ((callback: () => void, delay = 0) => {
      const id = ++timerId;
      timers.set(id, { at: now + delay, callback });
      return id;
    }) as unknown as typeof setTimeout;
    globalThis.clearTimeout = ((id: number) =>
      timers.delete(id)) as unknown as typeof clearTimeout;
    const config: RunConfig = {
      serverUrl: 'ws://mock.invalid/v3/ws',
      createRoom: true,
      joinCode: null,
      peers: linger || !exchange ? 3 : 2,
      maxPlayers: null,
      expectTotalPeers: null,
      leaveOnGameStart: false,
      gameName: 'run-cutoff',
      playerName: 'test',
      appId: 'test',
      platform: 'test',
      exchange,
      relayPayload: null,
      crippleIce: false,
      p2pTimeoutSecs,
      p2pRetryCount: 0,
      runForSecs: 1,
      successReleaseEnabled: linger,
      protocolVersion: 3,
      supportedTopologies: ['mesh'],
      supportedTransports: ['webrtc', 'relay'],
      gameDataFormat: 'json',
      sdkVersion: 'test',
      elapsedBeforeStartMs: 0,
    };
    running = run(config);
    void running.then((code) => {
      result = code;
    });
    await turn();
    if (scenario === 'fallback') {
      connection.sctp.transport.transition('failed');
      connection.sctp.transport.transition('closed');
      connection.sctp.transition('closed');
    }
    if (scenario !== 'fallback') {
      socket.deliver('Signal', { from: peer, generation: me, signal: { Offer: 'offer' } });
      await turn();
      for (const label of ['reliable', 'unreliable']) {
        const channel = new Channel(label);
        connection.ondatachannel?.({ channel });
        channel.readyState = 'open';
        channel.onopen?.();
        if (
          scenario !== `missing-${label}` &&
          scenario !== `live-received-${label}` &&
          scenario !== `late-received-${label}` &&
          scenario !== `queued-decoded-text-${label}` &&
          scenario !== `queued-decoded-binary-${label}` &&
          scenario !== `queued-received-${label}` &&
          scenario !== `queued-expired-${label}` &&
          scenario !== `queued-expired-late-${label}` &&
          scenario !== `queued-replanned-${label}` &&
          scenario !== `queued-retired-${label}` &&
          scenario !== `recovered-received-${label}`
        )
          channel.onmessage?.({ data: JSON.stringify({ from: peer, channel: label, seq: 0 }) });
      }
      if (scenario === 'answered') {
        await turn();
        cutoffOnAnswer = true;
        socket.deliver('Signal', {
          from: peer,
          generation: me,
          signal: { Offer: 'renegotiate' },
        });
        await turn();
        assert(result === 0, 'a completed Answer permits success at cutoff');
        assert(
          JSON.stringify(transportStatuses) ===
            JSON.stringify(p2pTimeoutSecs === 0 ? [false, true] : [true]),
          'completed peer work must not publish transport loss at cutoff',
        );
        assert(
          events.filter((event) => event['event'] === 'fallback_engaged').length ===
            (p2pTimeoutSecs === 0 ? 1 : 0),
          'completed peer work must not announce fallback at cutoff',
        );
        continue;
      }
      if (!live || scenario.startsWith('queued-expired-'))
        socket.deliver('Signal', {
          from: peer,
          generation: me,
          signal: { IceCandidate: 'held' },
        });
      await turn();
      assert(
        events.some((event) => event['event'] === 'p2p_pair_connected'),
        `${scenario}: formed pair is observed`,
      );
      // Drain any earlier linger wake while the candidate remains suspended.
      now = 500;
      for (const [id, timer] of [...timers])
        if (timer.at <= now) {
          timers.delete(id);
          timer.callback();
        }
      await turn();
    }
    if (linger) {
      assert(
        events.some((event) => event['event'] === 'success_criteria_met'),
        'initial exchange reaches held success',
      );
      successReleased = true;
      now = 1200;
      for (const [id, timer] of [...timers])
        if (timer.at <= now) {
          timers.delete(id);
          timer.callback();
        }
      await turn();
      socket.deliver('Pong');
      await turn();
      assert(
        [...timers.values()].some((timer) => timer.at === 1450),
        'release arms the original linger cutoff',
      );
      freshExchange = true;
      const freshPeer = replacementLinger ? peer : latePeer;
      const freshGeneration = replacementLinger ? latePeer : me;
      socket.deliver('SessionPlan', {
        generation: freshGeneration,
        topology: 'mesh',
        transport: 'webrtc',
        fallback: 'relay',
        ice_servers: [],
        peers: (replacementLinger ? [peer] : [peer, latePeer]).map((player_id) => ({
          player_id,
          initiate: false,
        })),
      });
      await turn();
      socket.deliver('Signal', {
        from: freshPeer,
        generation: freshGeneration,
        signal: { Offer: 'extra-peer' },
      });
      await turn();
      const fresh: Channel[] = [];
      for (const label of ['reliable', 'unreliable']) {
        const channel = new Channel(label);
        fresh.push(channel);
        connection.ondatachannel?.({ channel });
        channel.readyState = 'open';
        channel.onopen?.();
        if (scenario.includes('sent-') || !scenario.endsWith(`-${label}`))
          channel.onmessage?.({
            data: JSON.stringify({ from: freshPeer, channel: label, seq: 0 }),
          });
      }
      socket.deliver('PeerTransportStatus', {
        peer_id: freshPeer,
        transport: 'webrtc',
        connected: true,
      });
      await turn();
      assert(result === undefined, 'the added peer has unpaid exchange debt during linger');
      const missing = fresh.find((channel) => scenario.endsWith(`-${channel.label}`))!;
      if (scenario.startsWith('linger-queued-')) {
        holdOutput = true;
        fresh
          .find((channel) => channel !== missing)!
          .onmessage?.({ data: 'unrelated traffic' });
        await turn();
        assert(outputHeld, 'prior output holds the fresh receipt handler');
      }
      now = cutoff;
      if (scenario.includes('sent-')) {
        socket.deliver('Pong');
      } else {
        missing.onmessage?.({
          data: JSON.stringify({ from: freshPeer, channel: missing.label, seq: 0 }),
        });
      }
      if (scenario.startsWith('linger-queued-')) {
        now = 1451;
        holdOutput = false;
        holdReceiptOutput = cutoff < 1450;
        releaseOutput();
      }
      await turn();
      if (holdReceiptOutput) {
        assert(
          receiptOutputHeld && result === undefined,
          `${scenario}: timely receipt remains admitted across the linger cutoff`,
        );
        assert(
          ![...timers.values()].some((timer) => timer.at <= now),
          `${scenario}: linger admission drain must not arm an expired diagnostic wake`,
        );
        holdReceiptOutput = false;
        releaseReceiptOutput();
        await turn();
      }
      if (cutoff < 1450 && !scenario.startsWith('linger-queued-')) {
        assert(result === undefined, 'timely exchange keeps the original linger');
        now = 1450;
        socket.deliver('Pong');
        await turn();
      }
      assert(
        result === (cutoff < 1450 ? 0 : EXIT_CRITERIA_UNMET),
        `${scenario}/${cutoff}: exchange must complete before linger expiry; observed ${result}`,
      );
      continue;
    }
    if (scenario.startsWith('queued-') || scenario.startsWith('recovered-received-')) {
      const channel = channels.find((channel) => scenario.endsWith(`-${channel.label}`));
      assert(channel !== undefined, 'find the exact missing label');
      if (scenario.startsWith('queued-')) {
        holdOutput = true;
        const other = channels.find((other) => other !== channel)!;
        other.onmessage?.({ data: 'unrelated traffic' });
        await turn();
        assert(outputHeld, 'the prior input handler waits for output acknowledgment');
      }
      now = scenario.startsWith('queued-decoded-') ? cutoff : 1099;
      if (scenario.startsWith('queued-replanned-')) {
        socket.deliver('SessionPlan', {
          generation: latePeer,
          topology: 'mesh',
          transport: 'webrtc',
          fallback: 'relay',
          ice_servers: [],
          peers: [{ player_id: peer, initiate: false }],
        });
      }
      if (scenario.startsWith('queued-retired-')) {
        socket.deliver('PlayerLeft', { player_id: peer, epoch: 1, final_seq: 0 });
      }
      if (!scenario.startsWith('queued-expired-late-')) {
        const text = JSON.stringify({ from: peer, channel: channel!.label, seq: 0 });
        const data = scenario.startsWith('queued-decoded-binary-')
          ? new TextEncoder().encode(text).buffer
          : text;
        if (scenario.startsWith('queued-decoded-')) {
          // Raw arrival precedes cutoff; ordinary UTF-8 normalization finishes later.
          if (scenario.startsWith('queued-decoded-binary-')) {
            TextDecoder.prototype.decode = function (input, options) {
              const decoded = originalDecode.call(this, input, options);
              now = 1101;
              return decoded;
            };
          } else {
            TextEncoder.prototype.encodeInto = function (input, destination) {
              const sized = originalEncodeInto.call(this, input, destination);
              now = 1101;
              return sized;
            };
          }
        }
        channel!.onmessage?.({ data });
        if (
          scenario.startsWith('queued-expired-') ||
          scenario.startsWith('queued-replanned-') ||
          scenario.startsWith('queued-retired-')
        ) {
          channel!.onmessage?.({
            data:
              channel!.label === 'reliable'
                ? 'gameplay-before-retirement'
                : new TextEncoder().encode('gameplay-before-retirement').buffer,
          });
        }
        if (scenario.startsWith('queued-decoded-'))
          assert(now === 1101, 'UTF-8 normalization completes after the run cutoff');
        TextEncoder.prototype.encodeInto = originalEncodeInto;
        TextDecoder.prototype.decode = originalDecode;
      }
      if (scenario.startsWith('queued-')) now = 1101;
      if (scenario.startsWith('queued-expired-')) {
        for (const [id, timer] of [...timers])
          if (timer.at <= now) {
            timers.delete(id);
            timer.callback();
          }
        assert(connection.closed, 'the concurrent operation expires before output drains');
        const before = events.filter((event) => event['event'] === 'channel_message').length;
        // An old browser handler can still be delivered after physical teardown.
        channel!.onmessage?.({
          data: JSON.stringify({ from: peer, channel: channel!.label, seq: 0 }),
        });
        channel!.onmessage?.({ data: 'gameplay-after-retirement' });
        assert(
          events.filter((event) => event['event'] === 'channel_message').length === before,
          'a post-timeout callback cannot publish a new receipt',
        );
      }
      holdOutput = false;
      holdReceiptOutput = scenario.startsWith('queued-received-');
      releaseOutput();
      await turn();
      if (holdReceiptOutput) {
        /* The earlier handler finalizes after cutoff with a timely receipt still
         * queued. Its wake must stay parked while that receipt awaits output. */
        assert(
          receiptOutputHeld && result === undefined,
          `${scenario}: timely admitted receipt still waits for its output acknowledgment`,
        );
        assert(
          ![...timers.values()].some((timer) => timer.at <= now),
          `${scenario}: deferred terminal processing must not arm a zero-delay wake`,
        );
        holdReceiptOutput = false;
        releaseReceiptOutput();
        await turn();
      }
      if (scenario.startsWith('recovered-')) {
        now = 1500;
        socket.deliver('Pong');
        await turn();
      }
      assert(
        result ===
          (!exchange ||
          (scenario.startsWith('queued-decoded-') && cutoff >= 1100) ||
          scenario.startsWith('queued-retired-') ||
          scenario.startsWith('queued-replanned-') ||
          scenario.startsWith('queued-expired-late-')
            ? EXIT_CRITERIA_UNMET
            : 0),
        `${scenario}: pre-cutoff receipt survives only physical retirement; observed ${result}`,
      );
      assert(
        !events.some((event) => event['text'] === 'gameplay-after-retirement'),
        'a retired callback cannot mint gameplay input',
      );
      if (scenario.startsWith('queued-expired-')) {
        assert(
          events.filter(
            (event) =>
              event['event'] === 'channel_message' &&
              event['label'] === channel!.label &&
              event['text'] === JSON.stringify({ from: peer, channel: channel!.label, seq: 0 }),
          ).length === (scenario.startsWith('queued-expired-late-') ? 0 : 1),
          'publish only the timely receipt exactly once after output drains',
        );
      }
      if (
        scenario.startsWith('queued-expired-') ||
        scenario.startsWith('queued-replanned-') ||
        scenario.startsWith('queued-retired-')
      ) {
        assert(
          events.filter(
            (event) =>
              event['event'] === 'channel_message' &&
              event['text'] === 'gameplay-before-retirement',
          ).length ===
            (scenario.startsWith('queued-expired-') &&
            !scenario.startsWith('queued-expired-late-')
              ? 1
              : 0),
          `${scenario}: admitted gameplay payload survives physical retirement and respects membership replacement`,
        );
      }
      continue;
    }
    if (scenario.startsWith('recovered-')) {
      now = 800;
      socket.deliver('Pong');
      await turn();
      assert(result === 0, `${scenario}: successful pre-cutoff retry can complete the run`);
      assert(
        sendAttempts.some(
          (attempt) => attempt.at === 500 && scenario.endsWith(`-${attempt.label}`),
        ),
        `${scenario}: retry the unpaid label before cutoff`,
      );
      assert(
        !diagnostics.some((line) => line.startsWith('Exchange timeout')),
        `${scenario}: completed exchange has no unpaid timeout`,
      );
      continue;
    }
    assert(result === undefined, `${scenario}: pending work keeps the run live before cutoff`);
    now = cutoff;
    if (scenario.startsWith('late-received-')) {
      const channel = channels.find((channel) => scenario === `late-received-${channel.label}`);
      channel?.onmessage?.({
        data: JSON.stringify({ from: peer, channel: channel.label, seq: 0 }),
      });
      await turn();
      assert(
        result === EXIT_CRITERIA_UNMET,
        `${scenario}: receipt at ${cutoff} cannot pay expired debt; observed ${result}`,
      );
      assert(
        events.some(
          (event) => event['event'] === 'channel_message' && event['label'] === channel?.label,
        ),
        `${scenario}: late traffic remains observable`,
      );
      const snapshots = diagnostics.filter((line) =>
        line.startsWith(`Exchange timeout for ${peer}: `),
      );
      assert(snapshots.length === 1, `${scenario}: retain the unpaid peer snapshot`);
      const snapshot = JSON.parse(snapshots[0]!.split(': ').slice(1).join(': '));
      assert(
        JSON.stringify(snapshot.missing_received) === JSON.stringify([channel!.label]),
        `${scenario}: retain the exact missing receipt label`,
      );
      assert(
        snapshot.received_probes[channel!.label].outside_window === 1 &&
          snapshot.received_probes[channel!.label].valid === undefined,
        `${scenario}: distinguish an admitted late probe from absent traffic`,
      );
      continue;
    }
    // Deliver the latest room wake first. Leave the due peer timer uncalled.
    const wake = [...timers.values()].at(-1);
    // A blocked send keeps its 50 ms retry wake. Deliver it late at the run
    // cutoff, as a delayed browser task would, without extending the run.
    const expectedWake =
      scenario.startsWith('live-sent-') ||
      scenario.startsWith('late-sent-') ||
      scenario === 'missing-unreliable' ||
      scenario === 'live-received-unreliable'
        ? 550
        : 1100;
    assert(
      wake !== undefined && wake.at === expectedWake,
      `${scenario}: room wake targets the next retry or cutoff; observed ${wake?.at}`,
    );
    if (timerOrder === 'peer-first') {
      const peerTimer = [...timers.values()].find(
        (timer) => timer !== wake && timer.at === now,
      );
      assert(peerTimer !== undefined, `${scenario}: peer timer also targets cutoff`);
      peerTimer?.callback();
      await turn();
    }
    wake?.callback();
    await turn();
    assert(
      sendAttempts.every((attempt) => attempt.at < 1100),
      `${scenario}: no exchange send starts at or after cutoff`,
    );
    assert(
      result === (unpaid ? EXIT_CRITERIA_UNMET : 0),
      `${scenario}: cutoff uses logical debt, observed exit ${result}`,
    );
    assert(connection.closed, `${scenario}: cutoff retires the pending link`);
    if (scenario === 'fallback') {
      const timeout = diagnostics.find((line) =>
        line.startsWith(`P2P link lost for ${peer}: `),
      );
      assert(timeout !== undefined, 'negotiation timeout retains pre-retirement evidence');
      const { link } = JSON.parse(timeout!.slice(timeout!.indexOf('{')));
      assert(
        link.dtlsState === 'closed' &&
          link.transportStateHistory.some(
            (entry: { dtlsState: string }) => entry.dtlsState === 'failed',
          ),
        'timeout output retains DTLS failure after the live state has closed',
      );
    }
    const expectedStatuses = live
      ? p2pTimeoutSecs === 0
        ? [false, true]
        : [true]
      : scenario === 'fallback'
        ? [false]
        : p2pTimeoutSecs === 0
          ? [false, true, false]
          : [true, false];
    assert(
      JSON.stringify(transportStatuses) === JSON.stringify(expectedStatuses),
      `${scenario}: active expired work keeps the existing transport-loss report`,
    );
    assert(
      events.filter((event) => event['event'] === 'fallback_engaged').length ===
        expectedStatuses.filter((connected) => !connected).length,
      'active expired work preserves fallback event ordering',
    );
    assert(
      !unpaid ||
        events.some((event) => String(event['message']).includes('exchange incomplete')),
      'unpaid receipts remain required',
    );
    const snapshots = diagnostics.filter((line) =>
      line.startsWith(`Exchange timeout for ${peer}: `),
    );
    assert(
      snapshots.length === (unpaid ? 1 : 0),
      `${scenario}: snapshot only unpaid peers once`,
    );
    if (unpaid) {
      const snapshot = JSON.parse(snapshots[0]!.split(': ').slice(1).join(': '));
      assert(snapshot.connected === live, 'snapshot identifies current pair membership');
      const missingLabel = scenario.endsWith('unreliable') ? 'unreliable' : 'reliable';
      const missingSent =
        scenario.startsWith('live-sent-') || scenario.startsWith('late-sent-')
          ? [missingLabel]
          : [];
      const missingReceived =
        scenario.startsWith('live-sent-') || scenario.startsWith('late-sent-')
          ? []
          : [missingLabel];
      assert(
        JSON.stringify(snapshot.missing_sent) === JSON.stringify(missingSent),
        'name missing sends',
      );
      assert(
        JSON.stringify(snapshot.missing_received) === JSON.stringify(missingReceived),
        'name missing receipts',
      );
      if (live) {
        assert(
          snapshot.link.signalingState === 'stable' &&
            snapshot.link.iceGatheringState === 'complete' &&
            snapshot.link.dtlsState === 'connected' &&
            snapshot.link.sctpState === 'connected' &&
            snapshot.link.remoteDescriptionSet === true &&
            snapshot.link.remoteCandidateCount === 0 &&
            snapshot.link.pendingRemoteCandidates === 0,
          `${scenario}: emitted timeout retains the current negotiation phases`,
        );
        for (const label of ['reliable', 'unreliable']) {
          assert(
            snapshot.link.channels[label].readyState === 'open',
            `${scenario}: capture live ${label} before teardown`,
          );
          assert(
            snapshot.link.channels[label].openObserved,
            `${scenario}: retain observed ${label} open`,
          );
        }
      } else
        assert(snapshot.link === null, 'retired unpaid peer is retained with no physical link');
    }
    const eventCount = events.length;
    release();
    for (const channel of channels)
      channel.onmessage?.({
        data: JSON.stringify({ from: peer, channel: channel.label, seq: 0 }),
      });
    await turn();
    assert(events.length === eventCount, `${scenario}: late completion cannot change cutoff`);
  } finally {
    releaseReceiptOutput();
    releaseOutput();
    release();
    socket?.onclose?.();
    await running;
    await turn();
    console.error = originalError;
    performance.now = originalNow;
    TextEncoder.prototype.encodeInto = originalEncodeInto;
    TextDecoder.prototype.decode = originalDecode;
    globalThis.setTimeout = originalSetTimeout;
    globalThis.clearTimeout = originalClearTimeout;
    globalThis.RTCPeerConnection = originalPc;
    globalThis.WebSocket = originalSocket;
    if (originalWindow === undefined) Reflect.deleteProperty(globalThis, 'window');
    else Object.defineProperty(globalThis, 'window', originalWindow);
  }
}
console.error('ok - run cutoff retires peer work and preserves logical exchange debt');

// Ignore completed obligations and traffic from a peer that never connected.
{
  const ledger = new ExchangeLedger();
  for (const peer of ['paid', 'unsent', 'unreceived']) ledger.noteConnected(peer);
  for (const label of ['reliable', 'unreliable']) {
    ledger.noteSent('paid', label);
    ledger.noteReceived('paid', label);
    ledger.noteReceived('unsent', label);
    ledger.noteSent('unreceived', label);
    ledger.noteSent('unplanned', label);
  }
  assert(
    ledger.unpaidPeers().join(',') === 'unsent,unreceived',
    'only unpaid obligations need snapshots',
  );
  ledger.resetIncarnation('paid');
  assert(
    ledger.unpaidPeers().join(',') === 'paid,unsent,unreceived',
    'a restored incarnation owes fresh exchange',
  );
}
