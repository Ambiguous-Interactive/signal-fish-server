import { run } from './orchestrator.js';
import { EXIT_SUCCESS, type RunConfig } from '../shared/types.js';

function assert(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

/*
 * Regression #889: the unreliable exchange probe has zero SCTP retransmits.
 * One allowed loss must be retried until a receipt arrives; the reliable
 * receipt remains one-shot and fail-closed.
 */
const me = '00000000-0000-0000-0000-000000000001';
const peer = '00000000-0000-0000-0000-000000000002';

const originalSocket = globalThis.WebSocket;
const originalPc = globalThis.RTCPeerConnection;
const originalWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
const originalNow = performance.now;
const originalError = console.error;
const originalSetTimeout = globalThis.setTimeout;
const originalClearTimeout = globalThis.clearTimeout;
const diagnostics: string[] = [];
const events: Record<string, unknown>[] = [];
const sent: Array<{ label: string; text: string }> = [];
const connections: Connection[] = [];
let now = 100;
let nextTimerId = 0;
const timers = new Map<number, { at: number; callback: () => void }>();
let socket!: Socket;
let running: Promise<number> | undefined;

const turn = () => new Promise<void>((resolve) => originalSetTimeout(resolve, 0));

class Channel {
  readyState = 'connecting';
  readonly id: number;
  bufferedAmount = 0;
  maxPacketLifeTime = null;
  readonly ordered: boolean;
  readonly maxRetransmits: number | null;
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  failNextProbe = false;
  failNextAck = false;
  ackAttempts = 0;
  constructor(readonly label: string) {
    this.id = label === 'reliable' ? 1 : 3;
    this.ordered = label === 'reliable';
    this.maxRetransmits = this.ordered ? null : 0;
  }
  send(text: string): void {
    assert(this.readyState === 'open', `send on a live ${this.label} channel`);
    if (text.includes('signal_fish_exchange_ack')) {
      this.ackAttempts += 1;
      if (this.failNextAck) {
        this.failNextAck = false;
        throw new Error('ack send failed');
      }
      return;
    }
    if (this.failNextProbe) {
      this.failNextProbe = false;
      throw new Error('probe send failed');
    }
    sent.push({ label: this.label, text });
  }
  receive(from = peer): void {
    this.onmessage?.({ data: JSON.stringify({ from, channel: this.label, seq: 0 }) });
  }
}

class Connection {
  readonly channels = new Map<string, Channel>();
  connectionState = 'new';
  ondatachannel: ((event: { channel: Channel }) => void) | null = null;
  constructor() {
    connections.push(this);
  }
  getStats(): Promise<Map<string, object>> {
    return Promise.resolve(new Map());
  }
  createDataChannel(label: string): Channel {
    const channel = new Channel(label);
    this.channels.set(label, channel);
    return channel;
  }
  async createOffer() {
    return { type: 'offer', sdp: 'local-offer' };
  }
  async createAnswer() {
    return { type: 'answer', sdp: 'local-answer' };
  }
  async setLocalDescription(): Promise<void> {}
  async setRemoteDescription(): Promise<void> {}
  close(): void {
    for (const channel of this.channels.values()) channel.readyState = 'closed';
  }
  open(): void {
    this.connectionState = 'connected';
    for (const channel of this.channels.values()) {
      channel.readyState = 'open';
      channel.onopen?.();
    }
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
  deliver(type: string, data: Record<string, unknown> = {}): void {
    this.onmessage?.({ data: JSON.stringify({ type, data }) });
  }
  send(line: string): void {
    const frame = JSON.parse(line) as { type: string };
    if (frame.type === 'Authenticate')
      queueMicrotask(() => {
        this.deliver('Authenticated');
        this.deliver('ProtocolInfo', { protocol_version: 3 });
      });
    if (frame.type === 'JoinRoom')
      queueMicrotask(() => {
        this.deliver('RoomJoined', {
          player_id: me,
          room_id: me,
          room_code: 'TEST',
          lobby_state: 'finalized',
          ready_players: [],
          current_players: [me, peer].map((id) => ({ id, epoch: 1, seq: 0 })),
        });
        this.deliver('SessionPlan', {
          generation: me,
          topology: 'mesh',
          transport: 'webrtc',
          fallback: 'relay',
          ice_servers: [],
          peers: [{ player_id: peer, initiate: true }],
        });
      });
  }
  close(): void {
    this.readyState = 3;
  }
}

function advanceTimers(to: number): void {
  now = to;
  for (const [id, timer] of [...timers]) {
    if (timer.at <= now) {
      timers.delete(id);
      timer.callback();
    }
  }
}

try {
  console.error = (...items: unknown[]) => diagnostics.push(items.map(String).join(' '));
  performance.now = () => now;
  globalThis.setTimeout = ((callback: () => void, delay: number = 0) => {
    const id = ++nextTimerId;
    timers.set(id, { at: now + delay, callback });
    return id;
  }) as unknown as typeof setTimeout;
  globalThis.clearTimeout = ((id: number) =>
    timers.delete(id)) as unknown as typeof clearTimeout;
  globalThis.WebSocket = Socket as unknown as typeof WebSocket;
  globalThis.RTCPeerConnection = Connection as unknown as typeof RTCPeerConnection;
  Object.defineProperty(globalThis, 'window', {
    configurable: true,
    value: {
      __sf_emit: (line: string) => {
        events.push(JSON.parse(line));
      },
    },
  });
  const config: RunConfig = {
    serverUrl: 'ws://mock.invalid/v3/ws',
    createRoom: true,
    joinCode: null,
    peers: 2,
    maxPlayers: null,
    expectTotalPeers: null,
    leaveOnGameStart: false,
    gameName: 'retry-unreliable',
    playerName: 'test',
    appId: 'test',
    platform: 'test',
    exchange: true,
    relayPayload: null,
    crippleIce: false,
    p2pTimeoutSecs: 1,
    p2pRetryCount: 1,
    runForSecs: 2,
    successReleaseEnabled: false,
    protocolVersion: 3,
    supportedTopologies: ['mesh'],
    supportedTransports: ['webrtc', 'relay'],
    gameDataFormat: 'json',
    sdkVersion: 'test',
    elapsedBeforeStartMs: 0,
  };
  running = run(config);
  await turn();
  assert(connections.length === 1, 'create the mesh link');
  const link = connections[0]!;
  socket.deliver('Signal', {
    from: peer,
    generation: me,
    signal: { Answer: 'remote-answer' },
  });
  await turn();
  const reliable = link.channels.get('reliable')!;
  const unreliable = link.channels.get('unreliable')!;
  // The first reliable send fails, so the transport retry path must not send
  // it without logical send evidence. The ordinary pending path owns it.
  reliable.failNextProbe = true;
  // The first acknowledgment attempt fails, so a duplicate probe must retry it.
  reliable.failNextAck = true;
  link.open();
  await turn();

  const initial = sent.length;
  assert(initial === 1, `only the unreliable first probe is sent, got ${initial}`);
  assert(sent[0]?.label === 'unreliable', 'the unreliable label carries the first probe');
  // The peer's probes arrive, but that does not acknowledge ours. Our
  // unreliable probe is lost in the other direction and must still retry.
  // The reliable probe is withheld until after the acknowledgment checks so
  // the client cannot finish its success linger while they run.
  unreliable.receive();
  await turn();
  assert(reliable.ackAttempts === 1, 'the first acknowledgment attempt fails');
  // The sender retries its probe. The receiver must retry the failed ack even
  // though the logical receipt event is deduplicated.
  unreliable.receive();
  await turn();
  assert(reliable.ackAttempts === 2, 'a duplicate probe retries the acknowledgment');

  advanceTimers(200);
  await turn();
  const retries = sent.filter((probe) => probe.label === 'unreliable').length;
  assert(retries > 1, `an allowed unreliable loss is retried, got ${retries} sends`);
  const sendEvents = events.filter((event) => event['event'] === 'channel_message_sent');
  assert(
    sendEvents.length === 2 &&
      sendEvents.some((event) => event['label'] === 'reliable') &&
      sendEvents.some((event) => event['label'] === 'unreliable'),
    'the logical send event stays one per label, including the reliable retry',
  );

  // An acknowledgment on the wrong label is ordinary application data.
  unreliable.onmessage?.({ data: '{"signal_fish_exchange_ack":"unreliable"}' });
  await turn();
  advanceTimers(500);
  await turn();
  const retriesAfterWrongLabel = sent.filter((probe) => probe.label === 'unreliable').length;
  assert(retriesAfterWrongLabel > retries, 'a wrong-label acknowledgment cannot stop retries');

  // The peer acknowledges our probe on the reliable channel. That is the
  // delivery signal; an inbound probe alone is not.
  link.channels.get('reliable')!.onmessage?.({
    data: '{"signal_fish_exchange_ack":"unreliable"}',
  });
  await turn();
  advanceTimers(600);
  await turn();
  assert(
    sent.filter((probe) => probe.label === 'unreliable').length === retriesAfterWrongLabel,
    'the reliable ack stops further outbound retries',
  );

  // The peer's reliable probe repays the final exchange debt.
  reliable.receive();
  await turn();

  // The retry arrived. The exchange completes without another send event.
  advanceTimers(2100);
  await turn();
  const code = await running;
  assert(code === EXIT_SUCCESS, `retry restores the exact exchange, got exit ${code}`);
  assert(
    events.filter(
      (event) =>
        event['event'] === 'channel_message' && String(event['text']).includes('"channel"'),
    ).length === 2,
    'the retried receipt is admitted once per label',
  );
  originalError(
    'ok - allowed unreliable loss is retried while reliable receipts stay one-shot',
  );
} finally {
  socket?.close();
  advanceTimers(5_000);
  await running;
  console.error = originalError;
  performance.now = originalNow;
  globalThis.setTimeout = originalSetTimeout;
  globalThis.clearTimeout = originalClearTimeout;
  globalThis.WebSocket = originalSocket;
  globalThis.RTCPeerConnection = originalPc;
  if (originalWindow === undefined) Reflect.deleteProperty(globalThis, 'window');
  else Object.defineProperty(globalThis, 'window', originalWindow);
}
