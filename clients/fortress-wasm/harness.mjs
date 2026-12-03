import { createServer } from "node:http";
import { createRequire } from "node:module";
import { createHash, randomUUID } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { isAbsolute, join, normalize, resolve, sep } from "node:path";
import { spawn } from "node:child_process";
import net from "node:net";

const expectedThresholds = {
  target_confirmed_frames: 600,
  nominal_fps: 60,
  min_checksum_samples: 8,
  min_completed_messages_per_second: 120,
  max_pipeline_queue_depth: 64,
  max_oldest_queue_age_us: 500000,
  max_confirmation_lag: 8,
  max_rollback_depth: 8,
  max_stall_rate_permille: 20,
};
const reportKeys = [
  "schema_version", "status", "origin", "runtime_error", "role", "run_mode",
  "instance_nonce", "expected_remote_nonce", "player_id", "remote_player_id", "room_code",
  "browser_process_id", "browser_artifact", "build_sha", "signal_fish_client_version",
  "signal_fish_client_godot_version", "fortress_rollback_version", "godot_rust_version",
  "godot_runtime", "target", "target_os", "godot_threads",
  "worker_count", "callback_count", "poll_count", "active_callback_count", "callback_intervals",
  "acceptance_thresholds", "max_admissions_per_callback", "current_frame", "confirmed_frame",
  "game_frame", "game_checksum", "frames_advanced", "rollback_count", "max_rollback_depth",
  "stall_count", "wait_recommendations", "target_reached_callback", "wait_observations", "wait_generation_observations", "confirmation_lag_current", "confirmation_lag_max",
  "checksums_mismatched", "checksums_compared", "checksums_matched", "events_discarded_total",
  "client_game_data_sent", "client_game_data_sent_during_run", "client_game_data_received",
  "client_messages_undecodable", "final_pipeline_queue_depth", "peak_pipeline_queue_depth",
  "peak_oldest_queue_age_us", "relay_frames_enqueued", "relay_frames_enqueued_during_run",
  "relay_frames_received", "relay_malformed", "relay_wrong_destination", "relay_unknown_sender",
  "relay_outbound_overflow", "relay_inbound_overflow", "relay_encode_failures",
  "relay_inbound_queue_depth", "relay_inbound_overflow_fault", "overflow_replays_sent",
  "relay_completion_underflow", "relay_send_retries", "running_elapsed_ms",
  "relay_sent_sequence_count", "relay_sent_first_sequence", "relay_sent_last_sequence",
  "relay_sent_sequence_hash", "relay_received_sequence_count", "relay_received_first_sequence",
  "relay_received_last_sequence", "relay_received_sequence_hash",
];

const [mode, exportDirectoryArg, serverBinaryArg, artifactDirectoryArg, buildSha] =
  process.argv.slice(2);
if (mode === "self-test") {
  runHealthGateSelfTests();
  runWaitObservationSelfTests();
  runOriginalWaitReportSelfTests();
  runDrainGateSelfTests();
  runSyncGateSelfTests();
  runOverflowGateSelfTests();
  await runAttestationSourceSelfTests();
  runRestartGateSelfTests();
  await runServerLifecycleSelfTests();
  process.stdout.write("HEALTHY fortress-wasm health-gate self-test\n");
  process.exit(0);
}
if (!mode || !exportDirectoryArg || !serverBinaryArg || !artifactDirectoryArg || !buildSha) {
  throw new Error(
    "usage: node harness.mjs <released|negative|drain|restart|sync-close|inbound-overflow> <export-dir> <server-bin> <artifacts-dir> <build-sha>",
  );
}
if (!new Set(["released", "negative", "drain", "restart", "sync-close", "inbound-overflow"]).has(mode)) {
  throw new Error(`unsupported run mode: ${mode}`);
}
if (!isAbsolute(serverBinaryArg) || !existsSync(serverBinaryArg)) {
  throw new Error("server binary must be an existing absolute path");
}
if (!/^[0-9a-f]{40}$/.test(buildSha)) {
  throw new Error("build SHA must be a full lowercase Git object id");
}

let phaseMode = mode === "restart" ? "drain" : mode;
let expectedRunMode = {
  released: "healthy",
  negative: "negative_one_admission_per_callback",
  drain: "drain_probe",
  "sync-close": "sync_close_probe",
  "inbound-overflow": "inbound_overflow_probe",
}[phaseMode];

const fixtureDirectory = resolve(import.meta.dirname);
const exportDirectory = resolve(exportDirectoryArg);
const artifactRoot = resolve(artifactDirectoryArg, mode);
let artifactDirectory = mode === "restart" ? join(artifactRoot, "drain") : artifactRoot;
mkdirSync(artifactDirectory, { recursive: true });
const requireFromBrowser = createRequire(
  join(fixtureDirectory, "..", "browser", "package.json"),
);
const browserName = process.env.FORTRESS_WASM_BROWSER ?? "chromium";
if (!new Set(["chromium", "firefox"]).has(browserName)) {
  throw new Error(`unsupported browser: ${browserName}`);
}
const playwright = requireFromBrowser("playwright-core");
const browserType = playwright[browserName];
const browserExecutable = browserType.executablePath();
const browserStat = statSync(browserExecutable);
const browserArtifact = `${browserExecutable}:${browserStat.size}`;
const browserArtifactSha256 = createHash("sha256")
  .update(readFileSync(browserExecutable))
  .digest("hex");

const serverPort = await freePort();
const httpPort = await freePort();
let server;
let serverExitObserved;
let serverClosedObserved;
let serverChunks;
function startServer() {
  server = spawn(serverBinaryArg, [], {
    env: cleanServerEnvironment(serverPort, httpPort),
    stdio: ["ignore", "pipe", "pipe"],
  });
  const observed = observeServer(server);
  serverChunks = observed.chunks;
  serverExitObserved = observed.exit;
  serverClosedObserved = observed.closed;
}
startServer();
const httpServer = createServer((request, response) => {
  try {
    const pathname = new URL(request.url ?? "/", "http://fixture.invalid").pathname;
    if (pathname === "/favicon.ico") {
      response.writeHead(204, { "cache-control": "no-store" });
      response.end();
      return;
    }
    const relative = pathname === "/" ? "index.html" : pathname.slice(1);
    const candidate = normalize(join(exportDirectory, relative));
    if (!candidate.startsWith(`${exportDirectory}${sep}`) || !existsSync(candidate)) {
      response.writeHead(404, { "content-type": "text/plain" });
      response.end("not found");
      return;
    }
    response.writeHead(200, {
      "cache-control": "no-store",
      "content-type": contentType(candidate),
    });
    response.end(readFileSync(candidate));
  } catch (error) {
    response.writeHead(500, { "content-type": "text/plain" });
    response.end(String(error));
  }
});

let creator;
let joiner;
let creatorReport;
let joinerReport;
let activeCheckpoints;
let serverExit;
let drainedPeers;
let drainedServerPid;
try {
  await waitForServer();
  await new Promise((accept, reject) => {
    httpServer.once("error", reject);
    httpServer.listen(httpPort, "127.0.0.1", accept);
  });
  const pageUrl = `http://127.0.0.1:${httpPort}/index.html`;
  for (const phase of mode === "restart" ? ["drain", "released"] : [mode]) {
    phaseMode = phase;
    expectedRunMode = { released: "healthy", negative: "negative_one_admission_per_callback", drain: "drain_probe", "sync-close": "sync_close_probe", "inbound-overflow": "inbound_overflow_probe" }[phase];
    if (mode === "restart" && phase === "released") {
      artifactDirectory = join(artifactRoot, "released");
      mkdirSync(artifactDirectory, { recursive: true });
      startServer();
      await waitForServer();
      assertServerLive(server, "restarted server exited during bind");
    }
    await runPhase(pageUrl);
  }
} catch (error) {
  process.stderr.write(`BUSTED fortress-wasm ${mode}: ${error.stack ?? error}\n`);
  process.exitCode = 1;
} finally {
  await persistPeerArtifacts(joiner, joinerReport);
  await persistPeerArtifacts(creator, creatorReport);
  try {
    const closures = await Promise.allSettled([closePeer(joiner), closePeer(creator)]);
    for (const result of closures) {
      if (result.status === "rejected") {
        process.stderr.write(`BUSTED browser cleanup: ${result.reason}\n`);
        process.exitCode = 1;
      }
    }
  } finally {
    httpServer.close();
    try {
      await stopServer();
    } finally {
      writeFileSync(join(artifactDirectory, "server.log"), Buffer.concat(serverChunks));
    }
  }
}

async function runPhase(pageUrl) {
  const creatorNonce = randomUUID();
  const joinerNonce = randomUUID();
  creator = await launchPeer({
    role: "creator",
    roomCode: null,
    instanceNonce: creatorNonce,
    expectedRemoteNonce: joinerNonce,
    pageUrl,
  });
  const room = await waitForGlobal(creator, "__FORTRESS_ROOM_READY", 15_000);
  assertExactKeys(room, ["schema_version", "role", "instance_nonce", "room_code"], "room-ready");
  assert(room.schema_version === 3, "room-ready schema mismatch");
  assert(room.role === "creator", "room-ready role mismatch");
  assert(room.instance_nonce === creatorNonce, "room-ready nonce mismatch");
  assert(typeof room.room_code === "string" && room.room_code.length > 0, "empty room code");

  joiner = await launchPeer({
    role: "joiner",
    roomCode: room.room_code,
    instanceNonce: joinerNonce,
    expectedRemoteNonce: creatorNonce,
    pageUrl,
  });

  if (phaseMode === "inbound-overflow") {
    await runOverflowPhase(room.room_code);
    return;
  }

  if (isCloseProbe()) {
    activeCheckpoints = await Promise.all([
      waitForGlobal(creator, phaseMode === "drain" ? "__FORTRESS_ACTIVE" : "__FORTRESS_SYNC", 20_000),
      waitForGlobal(joiner, phaseMode === "drain" ? "__FORTRESS_ACTIVE" : "__FORTRESS_SYNC", 20_000),
    ]);
    for (const [index, peer] of [creator, joiner].entries()) {
      const checkpoint = activeCheckpoints[index];
      assertExactKeys(checkpoint, phaseMode === "drain" ? ["phase", "report"] : ["phase", "sync_progress", "report"], `${peer.role} checkpoint`);
      assert(checkpoint.phase === (phaseMode === "drain" ? "Running" : "Synchronizing"), `${peer.role}: wrong pre-fault phase`);
      assertExactKeys(checkpoint.report, reportKeys, `${peer.role} checkpoint report`);
      assert(checkpoint.report.origin === "rust-gdextension", `${peer.role}: checkpoint origin`);
      assert(checkpoint.report.runtime_error === null, `${peer.role}: unhealthy checkpoint`);
      const violations = phaseMode === "drain" ? activeGameViolations(checkpoint.report) : syncCheckpointViolations(checkpoint);
      assert(violations.length === 0, `${peer.role}: pre-close ${violations.join(", ")}`);
      assert(peer.logs.filter((line) => line.includes(phaseMode === "drain" ? "FORTRESS_WASM_ACTIVE " : "FORTRESS_WASM_SYNC ")).length === 1, `${peer.role}: one pre-close checkpoint`);
      writeFileSync(join(artifactDirectory, `${peer.role}-${phaseMode === "drain" ? "active" : "sync"}.json`), `${JSON.stringify(checkpoint, null, 2)}\n`);
    }
    assertServerLive(server, "server must be live before drain");
    serverExit = serverExitObserved;
    assert(server.kill("SIGTERM"), "deliver actual server drain");
  }

  [creatorReport, joinerReport] = await Promise.all([
    waitForGlobal(creator, "__FORTRESS_RESULT", isCloseProbe() ? 10_000 : 105_000),
    waitForGlobal(joiner, "__FORTRESS_RESULT", isCloseProbe() ? 10_000 : 105_000),
  ]);
  await new Promise((accept) => setTimeout(accept, 250));
  const creatorBrowser = await browserAttestation(creator);
  const joinerBrowser = await browserAttestation(joiner);
  writeFileSync(
    join(artifactDirectory, "creator-report.json"),
    `${JSON.stringify({ report: creatorReport, browser: creatorBrowser }, null, 2)}\n`,
  );
  writeFileSync(
    join(artifactDirectory, "joiner-report.json"),
    `${JSON.stringify({ report: joinerReport, browser: joinerBrowser }, null, 2)}\n`,
  );

  validateIdentityAndRuntime(
    creatorReport,
    joinerReport,
    creatorBrowser,
    joinerBrowser,
    room.room_code,
  );
  if (isCloseProbe()) {
    for (const [index, report] of [creatorReport, joinerReport].entries()) {
      const before = activeCheckpoints[index].report;
      assert(report.player_id === before.player_id && report.instance_nonce === before.instance_nonce, `${report.role}: identity changed at shutdown`);
      assert(report.frames_advanced >= before.frames_advanced, `${report.role}: progress moved backwards`);
      const violations = phaseMode === "drain" ? drainFailureViolations(report) : syncFailureViolations(report);
      assert(violations.length === 0, `${report.role}: shutdown ${violations.join(", ")}; runtime_error=${report.runtime_error}`);
    }
    let drainTimer;
    let exit;
    try {
      exit = await Promise.race([
        serverExit,
        new Promise((_, reject) => {
          drainTimer = setTimeout(() => reject(new Error("server drain deadline expired")), 5_000);
        }),
      ]);
    } finally {
      clearTimeout(drainTimer);
    }
    assert(exit.code === 0 && exit.signal === null, `server did not drain cleanly: ${JSON.stringify(exit)}`);
    await withDeadline(serverClosedObserved, 2_000, "server drain stdio close deadline expired");
    process.stdout.write(`HEALTHY fortress-wasm causal ${phaseMode === "drain" ? "server-drain" : "partial-handshake close"} failures\n`);
    if (mode === "restart") {
      drainedPeers = [creatorReport, joinerReport];
      drainedServerPid = server.pid;
    }
  } else {
    assertServerLive(server, "server exited before gameplay completion");
    const peerHealth = [
      ["creator", creatorReport, healthViolations("creator", creatorReport, phaseMode === "released")],
      ["joiner", joinerReport, healthViolations("joiner", joinerReport, phaseMode === "released")],
    ];
    const healthyViolations = peerHealth.flatMap(([, , violations]) => violations);
    if (phaseMode === "released") {
      for (const [name, report, violations] of peerHealth) {
        validateCompletedWaits(report, name);
        assert(
          report.max_admissions_per_callback > 1,
          `${name}: released graph never attempted multi-send admission`,
        );
        assert(
          report.callback_intervals.mean_us >= 8_000,
          `${name}: released graph observed a synthetic/too-fast callback mean`,
        );
        assert(
          violations.length === 0,
          `${name}: released graph failed P13 healthy gates:\n${violations.join("\n")}`,
        );
      }
      process.stdout.write(
        "HEALTHY fortress-wasm released-client interoperability\n",
      );
    } else {
      for (const [name, report, violations] of peerHealth) {
        assert(
          report.active_callback_count >= 600,
          `${name}: negative control did not run the healthy control's 600-callback active budget`,
        );
        assert(
          report.max_admissions_per_callback === 1,
          `${name}: negative control did not exercise exactly one maximum admission per callback`,
        );
        assert(
          report.callback_intervals.mean_us >= 8_000,
          `${name}: negative control observed a synthetic/too-fast callback mean`,
        );
        assert(violations.length > 0, `${name}: negative control unexpectedly satisfied every healthy gate`);
        assert(
          negativeControlDrainedItsDrivenBudget(report),
          `${name}: negative control did not exercise a non-vacuous capped workload`,
        );
        assert(
          report.checksums_matched === report.checksums_compared,
          `${name}: negative control checksum accounting disagreed`,
        );
        assert(
          report.client_game_data_sent_during_run <= report.active_callback_count * 2,
          `${name}: negative control did not break the per-callback completion gate`,
        );
        assert(
          report.client_game_data_sent_during_run * 1_000 < report.running_elapsed_ms * 120,
          `${name}: negative control did not break the completed-rate gate`,
        );
        assert(
          violations.every((violation) =>
            new RegExp(
              "current_frame=|confirmed_frame=|insufficient Fortress advancement|" +
                "fewer than 1200|non-nominal callback mean|oldest queue age|" +
                "stall_count|wait_recommendations|checksum agreement gate failed|" +
                "confirmation lag exceeded|rollback depth=|active wall time|" +
                "completed rate|sends per callback",
            ).test(violation),
          ),
          `${name}: negative control developed an unrelated healthy-gate failure:\n${violations.join("\n")}`,
        );
      }
      process.stdout.write(
        `BUSTED fortress-wasm expected negative control (${healthyViolations.length} healthy-gate violations)\n`,
      );
    }
  }
  if (mode === "restart" && phaseMode === "released") {
    const violations = restartIdentityViolations(drainedPeers, [creatorReport, joinerReport]);
    assert(violations.length === 0, `restart: ${violations.join(", ")}`);
    writeFileSync(join(artifactRoot, "restart-evidence.json"), `${JSON.stringify({
      server_binary: serverBinaryArg,
      build_sha: buildSha,
      server_port_before: serverPort,
      server_port_after: serverPort,
      drained_server_pid: drainedServerPid,
      restarted_server_pid: server.pid,
      drained_peers: drainedPeers.map(restartIdentity),
      restarted_peers: [creatorReport, joinerReport].map(restartIdentity),
    }, null, 2)}\n`);
    process.stdout.write("HEALTHY fortress-wasm same-port server restart with fresh healthy peers\n");
  }
  await persistPeerArtifacts(joiner, joinerReport);
  await persistPeerArtifacts(creator, creatorReport);
  await closePeer(joiner);
  await closePeer(creator);
  joiner = creator = undefined;
  joinerReport = creatorReport = undefined;
  writeFileSync(join(artifactDirectory, "server.log"), Buffer.concat(serverChunks));
}

async function runOverflowPhase(roomCode) {
  const peers = [creator, joiner];
  const active = await Promise.all(peers.map((peer) => waitForGlobal(peer, "__FORTRESS_ACTIVE", 20_000)));
  for (const [index, peer] of peers.entries()) {
    assert(active[index].phase === "Running", `${peer.role}: overflow before Running`);
    assert(activeGameViolations(active[index].report).length === 0, `${peer.role}: unhealthy overflow checkpoint`);
    writeFileSync(join(artifactDirectory, `${peer.role}-active.json`), `${JSON.stringify(active[index], null, 2)}\n`);
    await peer.page.evaluate(() => { globalThis.__FORTRESS_FREEZE_OVERFLOW = true; });
  }
  // Both consumers stop before the producer is released. Wait for all prior
  // transport writes to arrive so the capacity crossing has an exact baseline.
  await withDeadline((async () => {
    for (;;) {
      const snapshots = await Promise.all(peers.map((peer) => peer.page.evaluate(() => globalThis.__FORTRESS_OVERFLOW)));
      if (snapshots.every(Boolean)) {
        const reports = snapshots.map((snapshot) => snapshot.report);
        if (reports.every((report, index) => report.final_pipeline_queue_depth === 0
          && report.client_game_data_sent === report.relay_frames_enqueued
          && report.relay_sent_sequence_count === reports[1 - index].relay_received_sequence_count)) {
          activeCheckpoints = snapshots;
          return;
        }
      }
      await new Promise((accept) => setTimeout(accept, 20));
    }
  })(), 5_000, "overflow freeze did not settle prior transport traffic");
  const baseline = activeCheckpoints[1].report;
  assert(baseline.relay_inbound_queue_depth <= 256, "pre-fault queue already exceeded capacity");
  const replayCount = 257 - baseline.relay_inbound_queue_depth;
  writeFileSync(join(artifactDirectory, "overflow-baseline.json"), `${JSON.stringify({ snapshots: activeCheckpoints, replay_count: replayCount }, null, 2)}\n`);
  assertServerLive(server, "server must be live before inbound overflow");
  await creator.page.evaluate((count) => { globalThis.__FORTRESS_SEND_OVERFLOW = count; }, replayCount);
  joinerReport = await waitForGlobal(joiner, "__FORTRESS_RESULT", 10_000);
  await creator.page.waitForFunction(({ count, accepted }) => {
    const report = globalThis.__FORTRESS_OVERFLOW?.report;
    return report?.overflow_replays_sent === count && report.final_pipeline_queue_depth === 0
      && report.client_game_data_sent === report.relay_frames_enqueued
      && report.relay_sent_sequence_count === accepted + 1 && globalThis.__FORTRESS_RESULT === undefined;
  }, { count: replayCount, accepted: joinerReport.relay_received_sequence_count }, { timeout: 2_000 });
  creatorReport = (await creator.page.evaluate(() => globalThis.__FORTRESS_OVERFLOW)).report;
  validateIdentityAndRuntime(creatorReport, joinerReport, await browserAttestation(creator, "overflow"), await browserAttestation(joiner), roomCode);
  const violations = overflowFailureViolations(baseline, joinerReport, creatorReport, replayCount);
  assert(violations.length === 0, `inbound overflow: ${violations.join(", ")}`);
  assertServerLive(server, "overflow stopped the server");
  await persistPeerArtifacts(joiner, joinerReport);
  await persistPeerArtifacts(creator, creatorReport);
  process.stdout.write("BUSTED fortress-wasm expected causal inbound overflow (256 retained, one rejected)\n");
}

function overflowFailureViolations(before, after, producer, replayCount) {
  const failures = [];
  const check = (condition, message) => { if (!condition) failures.push(message); };
  const fault = after.relay_inbound_overflow_fault;
  check(before.relay_inbound_queue_depth + replayCount === 257 && before.relay_inbound_overflow === 0,
    "invalid capacity-crossing baseline");
  check(after.runtime_error?.startsWith("relay inbound queue capacity exceeded:") === true, "wrong terminal error");
  check(after.relay_inbound_overflow === 1 && after.relay_inbound_queue_depth === 256, "wrong overflow or retained queue count");
  check(fault?.capacity === 256 && fault?.retained === 256, "missing structured capacity evidence");
  check(fault?.sender === after.remote_player_id && fault?.epoch > 0 && fault?.server_sequence > 0, "wrong transport sender/epoch/sequence");
  check(fault?.last_accepted_sequence === after.relay_received_last_sequence
    && fault?.application_sequence === after.relay_received_last_sequence + 1, "rejected sequence advanced accepted ledger");
  check(after.relay_frames_received === before.relay_frames_received + replayCount - 1, "wrong accepted replay count");
  check(after.client_game_data_received === before.client_game_data_received + replayCount, "wrong transport replay count");
  check(after.relay_received_sequence_count === before.relay_received_sequence_count + replayCount - 1, "wrong accepted ledger count");
  check(after.player_id === before.player_id && after.instance_nonce === before.instance_nonce, "receiver identity changed after freeze");
  check(["frames_advanced", "game_frame", "current_frame", "game_checksum", "checksums_compared", "checksums_matched"]
    .every((key) => after[key] === before[key]), "consumer progressed after freeze");
  check(producer.runtime_error === null && producer.relay_inbound_overflow === 0
    && producer.relay_inbound_overflow_fault === null, "producer failed");
  check(producer.overflow_replays_sent === replayCount && producer.final_pipeline_queue_depth === 0,
    "producer did not drain bounded replay budget");
  check(producer.relay_sent_sequence_count === after.relay_received_sequence_count + 1
    && producer.relay_sent_last_sequence === fault?.application_sequence, "producer did not transport the rejected frame");
  for (const report of [after, producer]) {
    for (const key of ["relay_malformed", "relay_wrong_destination", "relay_unknown_sender", "relay_outbound_overflow", "relay_encode_failures", "relay_completion_underflow", "client_messages_undecodable", "checksums_mismatched"]) {
      check(report[key] === 0, `${report.role}: unrelated ${key}`);
    }
  }
  return failures;
}

function runOverflowGateSelfTests() {
  const before = { relay_inbound_queue_depth: 0, relay_inbound_overflow: 0, relay_frames_received: 20, client_game_data_received: 20, relay_received_sequence_count: 20,
    frames_advanced: 120, game_frame: 120, current_frame: 120, game_checksum: 42, checksums_compared: 4,
    checksums_matched: 4, player_id: "joiner", instance_nonce: "joiner-instance" };
  const after = { ...before, runtime_error: "relay inbound queue capacity exceeded: fault", relay_inbound_overflow: 1,
    relay_inbound_queue_depth: 256, remote_player_id: "creator", relay_received_last_sequence: 276,
    relay_frames_received: 276, client_game_data_received: 277, relay_received_sequence_count: 276,
    relay_inbound_overflow_fault: { capacity: 256, retained: 256, sender: "creator", epoch: 1, server_sequence: 277, last_accepted_sequence: 276, application_sequence: 277 } };
  const producer = { runtime_error: null, relay_inbound_overflow: 0, relay_inbound_overflow_fault: null, overflow_replays_sent: 257, final_pipeline_queue_depth: 0, relay_sent_sequence_count: 277, relay_sent_last_sequence: 277 };
  for (const report of [after, producer]) for (const key of ["relay_malformed", "relay_wrong_destination", "relay_unknown_sender", "relay_outbound_overflow", "relay_encode_failures", "relay_completion_underflow", "client_messages_undecodable", "checksums_mismatched"]) report[key] = 0;
  assert(overflowFailureViolations(before, after, producer, 257).length === 0, "valid overflow rejected");
  for (const patch of [{ runtime_error: "90-second Rust runtime deadline expired" }, { relay_inbound_queue_depth: 257 },
    { relay_inbound_overflow: 0 }, { relay_inbound_overflow_fault: null }, { relay_frames_received: 277 },
    { client_game_data_received: 276 }, { relay_received_sequence_count: 277 }, { frames_advanced: 121 }, { game_checksum: 43 }, { instance_nonce: "replacement" },
    { checksums_compared: 5 }, { relay_malformed: 1 },
    ...["capacity", "retained", "epoch", "server_sequence", "last_accepted_sequence", "application_sequence", "sender"]
      .map((key) => ({ relay_inbound_overflow_fault: { ...after.relay_inbound_overflow_fault, [key]: key === "sender" ? "unknown" : 0 } }))]) {
    assert(overflowFailureViolations(before, { ...after, ...patch }, producer, 257).length > 0, `overflow mutation accepted: ${JSON.stringify(patch)}`);
  }
  for (const patch of [{ overflow_replays_sent: 256 }, { final_pipeline_queue_depth: 1 }, { runtime_error: "disconnected" },
    { relay_sent_sequence_count: 276 }, { relay_sent_last_sequence: 276 }]) {
    assert(overflowFailureViolations(before, after, { ...producer, ...patch }, 257).length > 0, `producer mutation accepted: ${JSON.stringify(patch)}`);
  }
}

async function launchPeer({ role, roomCode, instanceNonce, expectedRemoteNonce, pageUrl }) {
  const logs = [];
  const errors = [];
  const launchOptions = {
    headless: true,
    executablePath: browserExecutable,
  };
  if (browserName === "chromium") {
    launchOptions.args = [
      "--disable-background-timer-throttling",
      "--disable-backgrounding-occluded-windows",
      "--disable-frame-rate-limit",
      "--disable-gpu-vsync",
      "--disable-renderer-backgrounding",
      "--disable-features=CalculateNativeWinOcclusion",
      "--enable-webgl",
      "--ignore-gpu-blocklist",
    ];
  } else {
    // Firefox parity for the Chromium arguments above. A CI runner has no GPU,
    // and the Godot web export aborts at boot on a missing WebGL2 feature
    // rather than rendering, so Firefox has to be pushed onto a software GL
    // stack from both directions:
    //
    //   - `webgl.force-enabled` bypasses the blocklist that refuses WebGL when
    //     no accelerated adapter is present. On a host that already resolves a
    //     software GL driver this alone is enough (verified by pref bisection:
    //     `webgl.forbid-software`, `gfx.webrender.*`, and
    //     `disable-fail-if-major-performance-caveat` each fail on their own).
    //   - `gfx.webrender.software` / `.all` keep compositing off the GPU path.
    //   - `LIBGL_ALWAYS_SOFTWARE` / `GALLIUM_DRIVER` force Mesa to load
    //     llvmpipe. Bypassing the blocklist does nothing if the loader never
    //     resolves a driver: Playwright's Firefox dependency list ships no GL
    //     packages at all (unlike its Chromium and WebKit lists), so the
    //     workflow installs Mesa's software rasterizer alongside these.
    //
    // The timer prefs keep background throttling off so the measured 60 Hz
    // callback cadence stays comparable across browsers.
    launchOptions.firefoxUserPrefs = {
      "webgl.force-enabled": true,
      "webgl.forbid-software": false,
      "webgl.disable-fail-if-major-performance-caveat": true,
      "gfx.webrender.software": true,
      "gfx.webrender.all": true,
      "dom.min_background_timeout_value": 4,
      "dom.timeout.enable_budget_timer_throttling": false,
    };
    launchOptions.env = {
      ...process.env,
      LIBGL_ALWAYS_SOFTWARE: "1",
      GALLIUM_DRIVER: "llvmpipe",
    };
  }
  const server = await browserType.launchServer(launchOptions);
  const pid = server.process()?.pid;
  const peer = {
    role,
    pid,
    server,
    browser: null,
    context: null,
    page: null,
    logs,
    errors,
  };
  try {
    assert(Number.isInteger(pid) && pid > 0, `${role}: missing independent ${browserName} PID`);
    peer.browser = await browserType.connect(server.wsEndpoint());
    peer.context = await peer.browser.newContext();
    await peer.context.addInitScript(
    ({ config }) => {
      globalThis.__FORTRESS_CONFIG = config;
      globalThis.__FORTRESS_WORKER_CONSTRUCTIONS = 0;
      for (const name of ["Worker", "SharedWorker"]) {
        const Original = globalThis[name];
        if (typeof Original === "function") {
          globalThis[name] = new Proxy(Original, {
            construct(target, args, newTarget) {
              globalThis.__FORTRESS_WORKER_CONSTRUCTIONS += 1;
              return Reflect.construct(target, args, newTarget);
            },
          });
        }
      }
    },
    {
      config: {
        schema_version: 3,
        server_url: `ws://127.0.0.1:${serverPort}/v2/ws`,
        role,
        room_code: roomCode,
        instance_nonce: instanceNonce,
        expected_remote_nonce: expectedRemoteNonce,
        run_mode: expectedRunMode,
        build_sha: buildSha,
        browser_process_id: pid,
        browser_artifact: `${browserArtifact}:${browserArtifactSha256}`,
      },
    },
    );
    peer.page = await peer.context.newPage();
    peer.page.on("console", (message) => {
      const line = `${message.type()}: ${message.text()}`;
      logs.push(line);
      if (message.type() === "error") errors.push(line);
    });
    peer.page.on("pageerror", (error) => errors.push(`pageerror: ${error.stack ?? error}`));
    peer.page.on("crash", () => errors.push("page crashed"));
    await assertWebGl2Available(peer);
    await peer.page.goto(pageUrl, { waitUntil: "load", timeout: 15_000 });
    return peer;
  } catch (error) {
    errors.push(`launch: ${error.stack ?? error}`);
    await persistPeerArtifacts(peer);
    await closePeer(peer);
    throw error;
  }
}

// Fail before loading the export if the browser cannot give it a WebGL2
// context, reporting the browser's own reason.
//
// The Godot web export needs WebGL2 and aborts at boot without it. Left to
// itself that surfaces as a bare 15-second wait for a page global, which is
// how the Firefox cell stayed unexplained across several runs. A canvas
// records `webglcontextcreationerror` with a `statusMessage` naming the actual
// obstacle (blocklisted adapter, no driver, failed context), so ask for it
// directly and put it in the failure.
async function assertWebGl2Available(peer) {
  const probe = await peer.page.evaluate(() => {
    const canvas = document.createElement("canvas");
    let statusMessage = null;
    canvas.addEventListener(
      "webglcontextcreationerror",
      (event) => {
        statusMessage = event.statusMessage ?? "(no statusMessage)";
      },
      { once: true },
    );
    const gl = canvas.getContext("webgl2");
    if (!gl) return { available: false, statusMessage, renderer: null };
    const debug = gl.getExtension("WEBGL_debug_renderer_info");
    return {
      available: true,
      statusMessage,
      renderer: debug
        ? gl.getParameter(debug.UNMASKED_RENDERER_WEBGL)
        : gl.getParameter(gl.RENDERER),
    };
  });
  peer.logs.push(`webgl2: available=${probe.available} renderer=${probe.renderer}`);
  assert(
    probe.available,
    `${peer.role}: ${browserName} cannot create a WebGL2 context, which the Godot ` +
      `web export requires to boot: ${probe.statusMessage ?? "(no reason reported)"}`,
  );
}

async function browserRuntimeValues(source) {
  return {
    crossOriginIsolated: globalThis.crossOriginIsolated,
    sharedArrayBufferType: typeof globalThis.SharedArrayBuffer,
    workerConstructions: globalThis.__FORTRESS_WORKER_CONSTRUCTIONS,
    serviceWorkerRegistrations:
      "serviceWorker" in navigator
        ? (await navigator.serviceWorker.getRegistrations()).length
        : 0,
    resultIdentity: source === "overflow"
      ? globalThis.__FORTRESS_OVERFLOW?.report.instance_nonce
      : globalThis.__FORTRESS_RESULT?.instance_nonce,
  };
}

async function browserAttestation(peer, source = "result") {
  const values = await peer.page.evaluate(browserRuntimeValues, source);
  return { ...values, browserName, browserPid: peer.pid, browserArtifact, browserArtifactSha256 };
}

async function runAttestationSourceSelfTests() {
  globalThis.__FORTRESS_OVERFLOW = { report: { instance_nonce: "live-snapshot" } };
  try {
    assert((await browserRuntimeValues("overflow")).resultIdentity === "live-snapshot", "live producer attestation lost Rust nonce");
    assert((await browserRuntimeValues("result")).resultIdentity === undefined, "terminal attestation used live snapshot fallback");
    globalThis.__FORTRESS_RESULT = { instance_nonce: "terminal-report" };
    assert((await browserRuntimeValues("result")).resultIdentity === "terminal-report", "terminal attestation lost Rust nonce");
    assert((await browserRuntimeValues("overflow")).resultIdentity === "live-snapshot", "producer attestation used wrong report");
  } finally {
    delete globalThis.__FORTRESS_RESULT;
    delete globalThis.__FORTRESS_OVERFLOW;
  }
}

/** Bind both reports to the expected build, browsers, room and delivery ledgers. */
function validateIdentityAndRuntime(creatorReport, joinerReport, creatorBrowser, joinerBrowser, roomCode) {
  for (const [name, report, browser] of [
    ["creator", creatorReport, creatorBrowser],
    ["joiner", joinerReport, joinerBrowser],
  ]) {
    assertExactKeys(report, reportKeys, `${name} report`);
    assert(report.schema_version === 3 && report.status === "complete", `${name}: incomplete schema`);
    assert(report.origin === "rust-gdextension", `${name}: report did not originate in Rust`);
    if (!isCloseProbe() && phaseMode !== "inbound-overflow") assert(report.runtime_error === null, `${name}: ${report.runtime_error}`);
    assert(report.role === name, `${name}: role mismatch`);
    assert(report.room_code === roomCode, `${name}: room mismatch`);
    assert(report.build_sha === buildSha, `${name}: current-checkout identity mismatch`);
    assert(report.signal_fish_client_version === "0.14.0", `${name}: client version drift`);
    assert(report.signal_fish_client_godot_version === "0.14.0", `${name}: Godot adapter version drift`);
    assert(report.fortress_rollback_version === "0.13.0", `${name}: Fortress version drift`);
    assert(report.godot_rust_version === "0.5.5", `${name}: godot-rust version drift`);
    assertExactKeys(
      report.godot_runtime,
      ["major", "minor", "patch", "status", "build", "hash", "string"],
      `${name} Godot runtime identity`,
    );
    assert(
      report.godot_runtime.major === 4 &&
        report.godot_runtime.minor === 7 &&
        report.godot_runtime.patch === 2 &&
        report.godot_runtime.status === "stable" &&
        report.godot_runtime.string === "4.7.2-stable (official)" &&
        report.godot_runtime.build === "official" &&
        typeof report.godot_runtime.hash === "string" &&
        report.godot_runtime.hash.length > 0,
      `${name}: Godot runtime identity drift`,
    );
    assert(report.target === "wasm32-unknown-emscripten" && report.target_os === "emscripten", `${name}: native fallback detected`);
    assert(report.godot_threads === false && report.worker_count === 0, `${name}: Rust thread/worker claim failed`);
    validateWaitObservations(report, name);
    validateWaitGenerationObservations(report, name);
    assert(report.callback_count === report.poll_count, `${name}: poll count differs from genuine Rust callbacks`);
    assertExactKeys(
      report.callback_intervals,
      ["samples", "min_us", "max_us", "mean_us", "p95_us", "p99_us"],
      `${name} callback intervals`,
    );
    assert(JSON.stringify(report.acceptance_thresholds) === JSON.stringify(expectedThresholds), `${name}: shared acceptance thresholds drifted`);
    assert(report.browser_process_id === browser.browserPid, `${name}: browser PID binding mismatch`);
    assert(browser.browserName === browserName, `${name}: browser name binding mismatch`);
    assert(report.instance_nonce === browser.resultIdentity, `${name}: page/report identity mismatch`);
    assert(report.browser_artifact === `${browserArtifact}:${browserArtifactSha256}`, `${name}: browser artifact mismatch`);
    assert(browser.crossOriginIsolated === false, `${name}: page unexpectedly cross-origin isolated`);
    assert(browser.sharedArrayBufferType === "undefined", `${name}: SharedArrayBuffer is exposed`);
    assert(browser.workerConstructions === 0 && browser.serviceWorkerRegistrations === 0, `${name}: worker use detected`);
  }
  assert(creatorReport.run_mode === expectedRunMode, "creator run-mode mismatch");
  assert(joinerReport.run_mode === creatorReport.run_mode, "peer run-mode mismatch");
  assert(creatorReport.instance_nonce !== joinerReport.instance_nonce, "duplicate instance nonces");
  assert(creatorReport.player_id !== joinerReport.player_id, "duplicate Signal Fish player ids");
  assert(creatorReport.browser_process_id !== joinerReport.browser_process_id, "peers share browser process");
  assert(creatorReport.expected_remote_nonce === joinerReport.instance_nonce, "creator expected-remote nonce mismatch");
  assert(joinerReport.expected_remote_nonce === creatorReport.instance_nonce, "joiner expected-remote nonce mismatch");
  assert(creatorReport.remote_player_id === joinerReport.player_id, "creator remote player mismatch");
  assert(joinerReport.remote_player_id === creatorReport.player_id, "joiner remote player mismatch");
  if (!isCloseProbe() && phaseMode !== "inbound-overflow") {
    assert(creatorReport.relay_sent_sequence_count === joinerReport.relay_received_sequence_count, "creator->joiner sequence count mismatch");
    assert(creatorReport.relay_sent_first_sequence === joinerReport.relay_received_first_sequence, "creator->joiner first sequence mismatch");
    assert(creatorReport.relay_sent_last_sequence === joinerReport.relay_received_last_sequence, "creator->joiner last sequence mismatch");
    assert(creatorReport.relay_sent_sequence_hash === joinerReport.relay_received_sequence_hash, "creator->joiner sequence ledger mismatch");
    assert(joinerReport.relay_sent_sequence_count === creatorReport.relay_received_sequence_count, "joiner->creator sequence count mismatch");
    assert(joinerReport.relay_sent_first_sequence === creatorReport.relay_received_first_sequence, "joiner->creator first sequence mismatch");
    assert(joinerReport.relay_sent_last_sequence === creatorReport.relay_received_last_sequence, "joiner->creator last sequence mismatch");
    assert(joinerReport.relay_sent_sequence_hash === creatorReport.relay_received_sequence_hash, "joiner->creator sequence ledger mismatch");
  }
  for (const peer of [creator, joiner]) {
    assert(peer.errors.length === 0, `${peer.role}: browser errors:\n${peer.errors.join("\n")}`);
    assert(peer.logs.filter((line) => line.includes("FORTRESS_WASM_RESULT ")).length === (phaseMode === "inbound-overflow" && peer.role === "creator" ? 0 : 1), `${peer.role}: wrong terminal report count`);
  }
}

function activeGameViolations(report) {
  const failures = [];
  if (!Number.isInteger(report.confirmed_frame) || report.confirmed_frame < 120 || report.confirmed_frame >= 600) failures.push("not an unfinished active game");
  for (const key of ["frames_advanced", "game_frame", "current_frame", "rollback_count", "checksums_compared", "client_game_data_sent", "client_game_data_received", "relay_sent_sequence_count", "relay_received_sequence_count"]) {
    if (!(report[key] > 0)) failures.push(`missing ${key}`);
  }
  if (report.checksums_compared !== report.checksums_matched) failures.push("checksum disagreement");
  for (const key of ["checksums_mismatched", "relay_malformed", "relay_wrong_destination", "relay_unknown_sender", "relay_outbound_overflow", "relay_inbound_overflow", "relay_encode_failures", "relay_completion_underflow", "client_messages_undecodable"]) {
    if (report[key] !== 0) failures.push(`unclean ${key}`);
  }
  return failures;
}

function isCloseProbe() {
  return phaseMode === "drain" || phaseMode === "sync-close";
}

function syncReportViolations(report) {
  const failures = [];
  for (const key of ["current_frame", "game_frame", "frames_advanced", "active_callback_count"]) {
    if (report[key] !== 0) failures.push(`gameplay before close: ${key}`);
  }
  for (const key of ["client_game_data_sent", "client_game_data_received", "relay_sent_sequence_count", "relay_received_sequence_count"]) {
    if (!Number.isSafeInteger(report[key]) || report[key] <= 0) failures.push(`missing ${key}`);
  }
  for (const key of ["checksums_mismatched", "relay_malformed", "relay_wrong_destination", "relay_unknown_sender", "relay_outbound_overflow", "relay_inbound_overflow", "relay_encode_failures", "relay_completion_underflow", "client_messages_undecodable"]) {
    if (report[key] !== 0) failures.push(`unclean ${key}`);
  }
  return failures;
}

function syncCheckpointViolations(checkpoint) {
  const failures = syncReportViolations(checkpoint.report);
  if (checkpoint.phase !== "Synchronizing") failures.push("not Synchronizing");
  const progress = checkpoint.sync_progress;
  if (!Array.isArray(progress) || progress.length !== 3 || !progress.every(Number.isSafeInteger)
      || progress[0] <= 0 || progress[0] >= progress[1] || progress[2] <= 0) failures.push("not a partial handshake");
  return failures;
}

function syncFailureViolations(report) {
  return [...syncReportViolations(report), ...shutdownCloseViolations(report)];
}

function runSyncGateSelfTests() {
  const report = Object.fromEntries(reportKeys.map((key) => [key, 0]));
  for (const key of ["client_game_data_sent", "client_game_data_received", "relay_sent_sequence_count", "relay_received_sequence_count"]) report[key] = 1;
  const checkpoint = { phase: "Synchronizing", sync_progress: [1, 5, 1], report };
  assert(syncCheckpointViolations(checkpoint).length === 0, "sync gate rejects a real partial handshake");
  for (const [name, change] of [
    ["no successful steps", { sync_progress: [0, 5, 1] }],
    ["completed handshake", { sync_progress: [5, 5, 1] }],
    ["no requests", { sync_progress: [1, 5, 0] }],
    ["wrong phase", { phase: "Running" }],
    ...["current_frame", "game_frame", "frames_advanced", "relay_inbound_overflow", "client_messages_undecodable"].map((key) => [key, { report: { ...report, [key]: 1 } }]),
    ...["client_game_data_sent", "client_game_data_received", "relay_sent_sequence_count", "relay_received_sequence_count"].map((key) => [key, { report: { ...report, [key]: 0 } }]),
  ]) {
    assert(syncCheckpointViolations({ ...checkpoint, ...change }).length > 0, `sync gate accepts ${name}`);
  }
  const close = "Signal Fish disconnected: code=Some(4000) server_shutdown; server going away: deadline_ms=1";
  assert(syncFailureViolations({ ...report, runtime_error: close }).length === 0, "sync close rejects causal failure");
  for (const reason of [null, "deadline expired", close.replace("4000", "1006"), close.replace("server_shutdown", "other"), close.split(";")[0]]) {
    assert(syncFailureViolations({ ...report, runtime_error: reason }).length > 0, `sync close accepts ${reason}`);
  }
}

function drainFailureViolations(report) {
  const failures = activeGameViolations(report);
  failures.push(...shutdownCloseViolations(report));
  return failures;
}

function shutdownCloseViolations(report) {
  const failures = [];
  const reason = report.runtime_error;
  if (typeof reason !== "string" || !reason.includes("Signal Fish disconnected:") || !reason.includes("code=Some(4000)") || !reason.includes("server_shutdown")) failures.push("missing authoritative shutdown close");
  if (typeof reason !== "string" || !reason.includes("server going away: deadline_ms=")) failures.push("missing shutdown advisory");
  if (typeof reason === "string" && /deadline expired|panicked/.test(reason)) failures.push("deadline or panic");
  return failures;
}

function runDrainGateSelfTests() {
  const active = { confirmed_frame: 120, checksums_matched: 1 };
  for (const key of ["frames_advanced", "game_frame", "current_frame", "rollback_count", "checksums_compared", "client_game_data_sent", "client_game_data_received", "relay_sent_sequence_count", "relay_received_sequence_count"]) active[key] = 1;
  for (const key of ["checksums_mismatched", "relay_malformed", "relay_wrong_destination", "relay_unknown_sender", "relay_outbound_overflow", "relay_inbound_overflow", "relay_encode_failures", "relay_completion_underflow", "client_messages_undecodable"]) active[key] = 0;
  const close = "Signal Fish disconnected: code=Some(4000), server_shutdown; server going away: deadline_ms=123";
  for (const [name, patch, accepted] of [
    ["causal failure", { runtime_error: close }, true],
    ["healthy completion", { runtime_error: null }, false],
    ["close without advisory", { runtime_error: "Signal Fish disconnected: code=Some(4000), server_shutdown" }, false],
    ["advisory without close", { runtime_error: "server going away: deadline_ms=123" }, false],
    ["wrong code", { runtime_error: close.replace("4000", "1001") }, false],
    ["wrong cause", { runtime_error: close.replace("server_shutdown", "protocol_error") }, false],
    ["deadline", { runtime_error: `${close}; deadline expired` }, false],
    ["panic", { runtime_error: `${close}; panicked` }, false],
    ["no gameplay", { runtime_error: close, confirmed_frame: 0 }, false],
    ["finished gameplay", { runtime_error: close, confirmed_frame: 600 }, false],
    ["no checksum evidence", { runtime_error: close, checksums_compared: 0, checksums_matched: 0 }, false],
    ["unrelated overflow", { runtime_error: close, relay_inbound_overflow: 1 }, false],
  ]) assert((drainFailureViolations({ ...active, ...patch }).length === 0) === accepted, `drain gate: ${name}`);
}

function healthViolations(name, report, validateWaits = false) {
  const failures = [];
  const check = (condition, description) => {
    if (!condition) failures.push(`${name}: ${description}`);
  };
  check(report.current_frame >= 600, `current_frame=${report.current_frame}`);
  check(report.confirmed_frame >= 600, `confirmed_frame=${report.confirmed_frame}`);
  check(report.game_frame >= 600 && report.frames_advanced >= 600, "insufficient Fortress advancement");
  check(report.active_callback_count >= 600, `active callbacks=${report.active_callback_count}`);
  check(report.callback_intervals.samples >= 599, "missing callback interval samples");
  check(report.callback_intervals.mean_us >= 8_000 && report.callback_intervals.mean_us <= 35_000, `non-nominal callback mean=${report.callback_intervals.mean_us}us`);
  check(report.callback_intervals.p99_us <= 100_000, `callback p99=${report.callback_intervals.p99_us}us`);
  check(report.client_game_data_sent_during_run >= 1_200, "fewer than 1200 completed client sends");
  check(report.client_game_data_received >= 1_200, "fewer than 1200 received client messages");
  check(report.relay_frames_enqueued_during_run >= 1_200, "fewer than 1200 admitted Fortress messages");
  check(report.relay_frames_received >= 1_200, "fewer than 1200 received Fortress messages");
  check(report.relay_frames_enqueued === report.client_game_data_sent, "send conservation failed");
  check(report.relay_frames_received === report.client_game_data_received, "receive conservation failed");
  check(report.final_pipeline_queue_depth === 0, `final pipeline depth=${report.final_pipeline_queue_depth}`);
  check(report.relay_inbound_overflow_fault === null && report.overflow_replays_sent === 0, "unexpected overflow probe evidence");
  check(report.peak_pipeline_queue_depth <= 64, `peak pipeline depth=${report.peak_pipeline_queue_depth}`);
  check(report.peak_oldest_queue_age_us <= 500_000, `oldest queue age=${report.peak_oldest_queue_age_us}us`);
  const forbidden = ["relay_malformed", "relay_wrong_destination", "relay_unknown_sender", "relay_outbound_overflow", "relay_inbound_overflow", "relay_encode_failures", "relay_completion_underflow", "client_messages_undecodable", "checksums_mismatched", "events_discarded_total"];
  if (!validateWaits) forbidden.push("wait_recommendations");
  for (const field of forbidden) check(report[field] === 0, `${field}=${report[field]}`);
  check(
    stallCountWithinThreshold(report),
    `stall_count=${report.stall_count} exceeds ${report.acceptance_thresholds.max_stall_rate_permille} per-mille of confirmed_frame=${report.confirmed_frame}`,
  );
  check(report.relay_send_retries <= 8, `relay_send_retries=${report.relay_send_retries}`);
  check(report.confirmation_lag_current <= 8 && report.confirmation_lag_max <= 8, "confirmation lag exceeded eight frames");
  check(report.max_rollback_depth <= 8, `rollback depth=${report.max_rollback_depth}`);
  check(report.checksums_compared >= 8 && report.checksums_matched === report.checksums_compared, "checksum agreement gate failed");
  check(report.game_checksum !== 0, "zero game checksum");
  check(report.running_elapsed_ms >= 9_000 && report.running_elapsed_ms <= 20_000, `active wall time=${report.running_elapsed_ms}ms`);
  const rate = (report.client_game_data_sent_during_run * 1_000) / report.running_elapsed_ms;
  check(rate >= 120, `completed rate=${rate.toFixed(1)} messages/s`);
  check(report.client_game_data_sent_during_run > report.active_callback_count * 2, "no more than two sends per callback");
  return failures;
}

function stallCountWithinThreshold(report) {
  return Number.isSafeInteger(report.stall_count) &&
    Number.isSafeInteger(report.confirmed_frame) &&
    report.stall_count >= 0 &&
    report.confirmed_frame >= 0 &&
    report.stall_count * 1_000 <=
      report.confirmed_frame * report.acceptance_thresholds.max_stall_rate_permille;
}

// The negative control's non-vacuity floor scales with the callback budget the
// run actually drove instead of an absolute constant. The admission cap is one
// send per callback, and measured drained runs sit at 99.5-103% of the driven
// budget, so a floor of exactly 600 demanded a literally perfect run: on
// fortress-wasm run 744 (issue #639) a fully working creator completed
// 598/600 sends (99.7%) and 597/600 enqueues under merge-day runner load, and
// this gate read the healthy control as vacuous. The 90% bound leaves ~30x
// margin on the measured loss rate, and the sibling
// `active_callback_count >= 600` gate still pins the unloaded 600-callback
// budget itself. The comparison is integer cross-multiplication, so the
// boundary has no float drift.
function negativeControlDrainedItsDrivenBudget(report) {
  const drivenBudget = report.active_callback_count;
  return drivenBudget >= 600 &&
    report.relay_frames_enqueued_during_run * 10 >= drivenBudget * 9 &&
    report.client_game_data_sent_during_run * 10 >= drivenBudget * 9;
}

/** Check bounded wait counts, fields and callback order without changing health limits. */
function validateWaitObservations(report, name) {
  const trace = report.wait_observations;
  assertExactKeys(trace, ["events", "omitted"], `${name} wait observations`);
  assert(Array.isArray(trace.events) && trace.events.length <= 64, `${name}: unbounded wait observations`);
  assert(Number.isSafeInteger(trace.omitted) && trace.omitted >= 0, `${name}: invalid omitted waits`);
  for (const key of ["wait_recommendations", "callback_count", "poll_count"]) {
    assert(Number.isSafeInteger(report[key]) && report[key] >= 0, `${name}: invalid ${key}`);
  }
  assert(trace.omitted === 0 || trace.events.length === 64, `${name}: omitted waits without a full prefix`);
  assert(trace.events.length + trace.omitted <= report.wait_recommendations, `${name}: excess wait observations`);
  let previousCallback = 0;
  let previousElapsed = 0;
  for (const event of trace.events) {
    assertExactKeys(event, [
      "elapsed_us", "callback", "poll", "callback_interval_us", "remote_poll_us", "advance_us", "frame_before_advance",
      "frame_before_poll", "current_frame", "confirmed_frame", "frames_ahead",
      "local_frames_behind", "remote_frames_behind", "skip_frames", "skipped_callbacks", "relay_received",
      "relay_queue_depth",
    ], `${name} wait event`);
    for (const key of ["elapsed_us", "callback", "poll", "remote_poll_us", "skip_frames", "skipped_callbacks", "relay_received", "relay_queue_depth"]) {
      assert(Number.isSafeInteger(event[key]) && event[key] >= 0, `${name}: invalid wait ${key}`);
    }
    for (const key of ["frame_before_poll", "current_frame", "confirmed_frame", "frames_ahead"]) {
      assert(Number.isSafeInteger(event[key]), `${name}: invalid wait ${key}`);
    }
    assert(event.advance_us === null || (Number.isSafeInteger(event.advance_us) && event.advance_us >= 0), `${name}: invalid advance duration`);
    assert(event.frame_before_advance === null || Number.isSafeInteger(event.frame_before_advance), `${name}: invalid advance frame`);
    assert(event.callback_interval_us === null ||
      (Number.isSafeInteger(event.callback_interval_us) && event.callback_interval_us >= 0), `${name}: invalid wait callback interval`);
    for (const key of ["local_frames_behind", "remote_frames_behind"]) {
      assert(event[key] === null || Number.isSafeInteger(event[key]), `${name}: invalid wait ${key}`);
    }
    assert(event.callback > 0 && event.poll === event.callback &&
      event.callback >= previousCallback && event.callback <= report.callback_count, `${name}: wait callback order`);
    assert(event.elapsed_us >= previousElapsed, `${name}: wait clock order`);
    assert(event.skip_frames > 0, `${name}: invalid wait skip`);
    previousCallback = event.callback;
    previousElapsed = event.elapsed_us;
  }
}

/** Account for every generated recommendation, including events still pending consumption. */
function validateWaitGenerationObservations(report, name) {
  const trace = report.wait_generation_observations;
  validateWaitObservations({ ...report, wait_observations: trace }, `${name} generation`);
  assert(trace.events.length + trace.omitted === report.wait_recommendations, `${name}: missing wait generations`);
  for (const event of trace.events) {
    assert(event.advance_us !== null && event.frame_before_advance !== null, `${name}: missing advance context`);
    assert(event.skip_frames === event.frames_ahead, `${name}: wait generation advantage`);
  }
  const consumed = report.wait_observations.events;
  for (let index = 0; index < Math.min(consumed.length, trace.events.length); index += 1) {
    const generation = trace.events[index];
    const consumption = consumed[index];
    assert(generation.callback < consumption.callback && generation.elapsed_us <= consumption.elapsed_us,
      `${name}: wait consumed before generation`);
    assert(generation.skip_frames === consumption.skip_frames, `${name}: wait skip changed`);
  }
}

/** Require one consumed event and the exact skipped advances for every live recommendation. */
function validateCompletedWaits(report, name) {
  const generated = report.wait_generation_observations;
  const consumed = report.wait_observations;
  const target = report.target_reached_callback;
  assert(Number.isSafeInteger(target) && target > 0 && target <= report.callback_count,
    `${name}: invalid target callback`);
  assert(generated.omitted === 0 && consumed.omitted === 0 &&
    generated.events.length === report.wait_recommendations &&
    consumed.events.length === report.wait_recommendations, `${name}: incomplete wait accounting`);
  let priorEnd = 0;
  for (let index = 0; index < consumed.events.length; index += 1) {
    const recommendation = generated.events[index];
    const wait = consumed.events[index];
    assert(recommendation.skipped_callbacks === 0 && recommendation.skip_frames >= 3,
      `${name}: invalid Fortress recommendation`);
    assert(recommendation.callback >= priorEnd && wait.callback === recommendation.callback + 1 &&
      wait.callback <= target, `${name}: wait was late or overlapped another wait`);
    assert(wait.skip_frames === recommendation.skip_frames, `${name}: wait skip changed`);
    assert(wait.skipped_callbacks === Math.min(recommendation.skip_frames, target - wait.callback),
      `${name}: wrong number of skipped advances`);
    priorEnd = wait.callback + wait.skipped_callbacks;
  }
}

/** Reject trace overflow and invalid callback identities without changing health limits. */
function runWaitObservationSelfTests() {
  const event = {
    elapsed_us: 100, callback: 2, poll: 2, callback_interval_us: 17_000,
    remote_poll_us: 42, advance_us: null, frame_before_advance: null, frame_before_poll: 100, current_frame: 100,
    confirmed_frame: 96, frames_ahead: 3, local_frames_behind: -3,
    remote_frames_behind: 3, skip_frames: 3, skipped_callbacks: 0, relay_received: 123, relay_queue_depth: 2,
  };
  const valid = { callback_count: 2, poll_count: 2, wait_recommendations: 1, wait_observations: { events: [event], omitted: 0 } };
  validateWaitObservations(valid, "valid trace");
  const generation = { ...event, callback: 1, poll: 1, elapsed_us: 90, advance_us: 12, frame_before_advance: 99 };
  const generated = { ...valid, wait_generation_observations: { events: [generation], omitted: 0 } };
  validateWaitGenerationObservations(generated, "generated then consumed");
  const completed = { ...generated, callback_count: 10, poll_count: 10, target_reached_callback: 9,
    wait_observations: { events: [{ ...event, skipped_callbacks: 3 }], omitted: 0 } };
  validateCompletedWaits(completed, "all skips applied");
  validateCompletedWaits({ ...completed, target_reached_callback: 4,
    wait_observations: { events: [{ ...event, skipped_callbacks: 2 }], omitted: 0 } }, "target ends a wait");
  for (const changed of [
    { wait_observations: { events: [], omitted: 0 } },
    { wait_observations: { events: [{ ...event, skipped_callbacks: 2 }], omitted: 0 } },
    { wait_observations: { events: [{ ...event, skipped_callbacks: 4 }], omitted: 0 } },
    { wait_observations: { events: [{ ...event, skip_frames: 1, skipped_callbacks: 1 }], omitted: 0 } },
    { target_reached_callback: 4,
      wait_observations: { events: [{ ...event, skip_frames: 4, skipped_callbacks: 2 }], omitted: 0 } },
    { wait_observations: { events: [{ ...event, callback: 3, poll: 3, skipped_callbacks: 3 }], omitted: 0 } },
  ]) {
    let rejected = false;
    try { validateCompletedWaits({ ...completed, ...changed }, "invalid completed wait"); }
    catch { rejected = true; }
    assert(rejected, `invalid completed wait passed: ${JSON.stringify(changed)}`);
  }

  validateWaitGenerationObservations({ ...generated, wait_observations: { events: [], omitted: 0 } }, "generated but pending");
  validateWaitGenerationObservations({ ...generated, wait_recommendations: 0, wait_observations: { events: [], omitted: 0 },
    wait_generation_observations: { events: [], omitted: 0 } }, "no generated waits");
  validateWaitGenerationObservations({ ...generated, wait_recommendations: 71, wait_observations: { events: [], omitted: 0 },
    wait_generation_observations: { events: Array(64).fill(generation), omitted: 7 } }, "bounded generation overflow");
  for (const changed of [
    { events: [], omitted: 0 },
    { events: [{ ...generation, advance_us: null }], omitted: 0 },
    { events: [{ ...generation, frame_before_advance: null }], omitted: 0 },
    { events: [{ ...generation, skip_frames: 2 }], omitted: 0 },
    { events: [{ ...generation, callback: 2, poll: 2 }], omitted: 0 },
    { events: [{ ...generation, elapsed_us: 101 }], omitted: 0 },
    { events: [{ ...generation, skip_frames: 2, frames_ahead: 2 }], omitted: 0 },
  ]) {
    let rejected = false;
    try { validateWaitGenerationObservations({ ...generated, wait_generation_observations: changed }, "invalid generation"); }
    catch { rejected = true; }
    assert(rejected, `invalid wait generation passed: ${JSON.stringify(changed)}`);
  }

  validateWaitObservations({ ...valid, wait_recommendations: 0, wait_observations: { events: [], omitted: 0 } }, "no waits");
  validateWaitObservations({ ...valid, callback_count: 0, poll_count: 0, wait_recommendations: 0, wait_observations: { events: [], omitted: 0 } }, "initial counters");
  validateWaitObservations({ ...valid, wait_observations: { events: [], omitted: 0 } }, "pending event");
  validateWaitObservations({ ...valid, wait_recommendations: 71, wait_observations: { events: Array(64).fill(event), omitted: 7 } }, "bounded overflow");
  validateWaitObservations({ ...valid, wait_observations: { events: [{ ...event, callback_interval_us: null, local_frames_behind: null, remote_frames_behind: null }], omitted: 0 } }, "unavailable estimates");
  validateWaitObservations({ ...valid, wait_observations: { events: [{ ...event, frame_before_poll: -1, current_frame: -1, confirmed_frame: -1, frames_ahead: -3 }], omitted: 0 } }, "signed frames");
  const invalidReports = [
    { events: Array(65).fill(event), omitted: 0 },
    { events: [event], omitted: -1 },
    { events: [event], omitted: 1 },
    { events: [{ ...event, poll: 1 }], omitted: 0 },
    { events: [{ ...event, skip_frames: 0 }], omitted: 0 },
    { events: [{ ...event, callback: 3, poll: 3 }], omitted: 0 },
    { events: [{ ...event, callback: 0, poll: 0 }], omitted: 0 },
    { events: [{ ...event, callback: 1.5, poll: 1.5 }], omitted: 0 },
    { events: [{ ...event, callback: "2", poll: "2" }], omitted: 0 },
    { events: [{ ...event, elapsed_us: 100.5 }], omitted: 0 },
    { events: [{ ...event, elapsed_us: "100" }], omitted: 0 },
    { events: [{ ...event, elapsed_us: -1 }], omitted: 0 },
    { events: [{ ...event, elapsed_us: Number.MAX_SAFE_INTEGER + 1 }], omitted: 0 },
    { events: [{ ...event, skip_frames: Number.MAX_SAFE_INTEGER + 1 }], omitted: 0 },
  ].map((trace) => ({ ...valid, wait_observations: trace }));
  const invalidNumbers = [undefined, null, "", "2", 2.5, Number.MAX_SAFE_INTEGER + 1, NaN, Infinity, false, true];
  for (const key of ["callback_count", "poll_count", "wait_recommendations"]) {
    for (const value of [...invalidNumbers, -1]) {
      invalidReports.push({ ...valid, [key]: value });
      invalidReports.push({ ...valid, [key]: value, wait_observations: { events: [], omitted: 0 } });
    }
  }
  for (const key of [
    "elapsed_us", "callback", "poll", "remote_poll_us", "skip_frames",
    "relay_received", "relay_queue_depth", "frame_before_poll", "current_frame",
    "confirmed_frame", "frames_ahead", "callback_interval_us", "local_frames_behind", "remote_frames_behind", "advance_us", "frame_before_advance",
  ]) {
    const nullable = ["callback_interval_us", "local_frames_behind", "remote_frames_behind", "advance_us", "frame_before_advance"].includes(key);
    const unsigned = ["elapsed_us", "callback", "poll", "remote_poll_us", "skip_frames", "relay_received", "relay_queue_depth", "callback_interval_us", "advance_us"].includes(key);
    for (const value of [...invalidNumbers.filter((value) => !(nullable && value === null)), ...(unsigned ? [-1] : [])]) {
      invalidReports.push({ ...valid, wait_observations: { events: [{ ...event, [key]: value }], omitted: 0 } });
    }
  }
  invalidReports.push({ ...valid, wait_observations: { events: [], omitted: 1 } });
  for (const report of invalidReports) {
    let rejected = false;
    try { validateWaitObservations(report, "invalid trace"); }
    catch { rejected = true; }
    assert(rejected, `invalid wait trace passed: ${JSON.stringify(report)}`);
  }
}

/*
 * Retained #1616 reports. In both phases the waiting peer advanced more
 * simulation frames than its remote, every application message was
 * delivered, and every compared checksum matched. Fortress recommends its
 * documented three-frame wait; the former live zero-wait gate rejected the
 * correct report. Pin both shapes so a return to that gate, a late
 * consumption, or a misapplied skip fails this self-test. The retained report
 * stays a failing wait control; the other health gates must pass with the wait
 * count cleared.
 */
function runOriginalWaitReportSelfTests() {
  const thresholds = {
    target_confirmed_frames: 600,
    nominal_fps: 60,
    min_checksum_samples: 8,
    min_completed_messages_per_second: 120,
    max_pipeline_queue_depth: 64,
    max_oldest_queue_age_us: 500_000,
    max_confirmation_lag: 8,
    max_rollback_depth: 8,
    max_stall_rate_permille: 20,
  };
  const base = {
    acceptance_thresholds: thresholds,
    confirmed_frame: 600,
    target_reached_callback: 600,
    stall_count: 0,
    events_discarded_total: 0,
    final_pipeline_queue_depth: 0,
    peak_pipeline_queue_depth: 4,
    peak_oldest_queue_age_us: 17_400,
    relay_malformed: 0,
    relay_wrong_destination: 0,
    relay_unknown_sender: 0,
    relay_outbound_overflow: 0,
    relay_inbound_overflow: 0,
    relay_inbound_overflow_fault: null,
    overflow_replays_sent: 0,
    relay_encode_failures: 0,
    relay_completion_underflow: 0,
    relay_send_retries: 0,
    client_messages_undecodable: 0,
    checksums_compared: 9,
    checksums_matched: 9,
    checksums_mismatched: 0,
    max_rollback_depth: 5,
    wait_recommendations: 1,
  };
  const restartGeneration = {
    elapsed_us: 4_119_400, callback: 251, poll: 251, callback_interval_us: 17_400,
    remote_poll_us: 0, advance_us: 100, frame_before_advance: 139,
    frame_before_poll: 139, current_frame: 140, confirmed_frame: 134,
    frames_ahead: 3, local_frames_behind: -4, remote_frames_behind: 2,
    skip_frames: 3, skipped_callbacks: 0, relay_received: 306, relay_queue_depth: 3,
  };
  const restartConsumption = {
    elapsed_us: 4_136_800, callback: 252, poll: 252, callback_interval_us: 17_500,
    remote_poll_us: 0, advance_us: null, frame_before_advance: null,
    frame_before_poll: 140, current_frame: 140, confirmed_frame: 135,
    frames_ahead: 3, local_frames_behind: -4, remote_frames_behind: 2,
    skip_frames: 3, skipped_callbacks: 3, relay_received: 308, relay_queue_depth: 1,
  };
  const initialGeneration = {
    elapsed_us: 3_918_700, callback: 239, poll: 239, callback_interval_us: 17_700,
    remote_poll_us: 0, advance_us: 0, frame_before_advance: 216,
    frame_before_poll: 216, current_frame: 217, confirmed_frame: 211,
    frames_ahead: 3, local_frames_behind: -4, remote_frames_behind: 3,
    skip_frames: 3, skipped_callbacks: 0, relay_received: 473, relay_queue_depth: 2,
  };
  const initialConsumption = {
    elapsed_us: 3_935_300, callback: 240, poll: 240, callback_interval_us: 16_600,
    remote_poll_us: 0, advance_us: null, frame_before_advance: null,
    frame_before_poll: 217, current_frame: 217, confirmed_frame: 212,
    frames_ahead: 3, local_frames_behind: -4, remote_frames_behind: 3,
    skip_frames: 3, skipped_callbacks: 3, relay_received: 475, relay_queue_depth: 1,
  };
  const reports = [
    {
      name: "original restart creator",
      artifact: "PR #1735 attempt 1, artifact 14553671583, creator build 213b9f9d",
      peer_frames_advanced: 730,
      report: {
        ...base,
        role: "creator",
        callback_count: 728,
        poll_count: 728,
        active_callback_count: 606,
        callback_intervals: {
          samples: 606, min_us: 0, max_us: 22_600, mean_us: 16_559,
          p95_us: 17_500, p99_us: 17_700,
        },
        current_frame: 603,
        game_frame: 603,
        game_checksum: 18_215_163_542_701_347_000,
        frames_advanced: 2_405,
        rollback_count: 565,
        confirmation_lag_current: 4,
        confirmation_lag_max: 6,
        client_game_data_sent: 1_323,
        client_game_data_sent_during_run: 1_314,
        client_game_data_received: 1_322,
        relay_frames_enqueued: 1_323,
        relay_frames_enqueued_during_run: 1_312,
        relay_frames_received: 1_322,
        running_elapsed_ms: 10_190,
        wait_generation_observations: { events: [restartGeneration], omitted: 0 },
        wait_observations: { events: [restartConsumption], omitted: 0 },
      },
    },
    {
      name: "original initial joiner",
      artifact: "PR #1741 attempt 1, artifact 14578928613, joiner build 8ada0232",
      peer_frames_advanced: 1_229,
      report: {
        ...base,
        role: "joiner",
        callback_count: 636,
        poll_count: 636,
        active_callback_count: 605,
        callback_intervals: {
          samples: 605, min_us: 0, max_us: 22_300, mean_us: 16_631,
          p95_us: 17_800, p99_us: 17_900,
        },
        peak_oldest_queue_age_us: 17_500,
        current_frame: 602,
        game_frame: 602,
        game_checksum: 1_046_881_508_083_177_000,
        frames_advanced: 1_957,
        rollback_count: 568,
        confirmation_lag_current: 3,
        confirmation_lag_max: 6,
        client_game_data_sent: 1_321,
        client_game_data_sent_during_run: 1_312,
        client_game_data_received: 1_321,
        relay_frames_enqueued: 1_321,
        relay_frames_enqueued_during_run: 1_310,
        relay_frames_received: 1_321,
        running_elapsed_ms: 10_201,
        wait_generation_observations: { events: [initialGeneration], omitted: 0 },
        wait_observations: { events: [initialConsumption], omitted: 0 },
      },
    },
  ];
  for (const { name, artifact, peer_frames_advanced, report } of reports) {
    validateWaitObservations(report, name);
    validateWaitGenerationObservations(report, name);
    validateCompletedWaits(report, name);
    assert(
      report.frames_advanced > peer_frames_advanced,
      `${name}: waiting peer must advance more simulation frames (${artifact})`,
    );
    const timing = retainedTimingViolations(name, report);
    assert(timing.length === 0, `${name}: retained timing evidence failed: ${timing}`);
    // Keep the attempt as a failing wait control. The other health gates must
    // pass when the wait count is cleared; this test does not change the
    // zero-wait acceptance policy.
    const gates = healthViolations(name, { ...report, wait_recommendations: 0 }, false);
    assert(gates.length === 0, `${name}: retained health gates failed: ${gates}`);
    const former = healthViolations(name, report, false);
    assert(
      former.length === 1 && former[0] === `${name}: wait_recommendations=1`,
      `${name}: former zero-wait gate did not reject the retained report: ${former}`,
    );
    const consumed = report.wait_observations.events[0];
    for (const changed of [
      { wait_observations: { events: [], omitted: 0 } },
      { wait_observations: { events: [{ ...consumed, callback: consumed.callback + 1,
        poll: consumed.poll + 1 }], omitted: 0 } },
      { wait_observations: { events: [{ ...consumed, skipped_callbacks: 2 }], omitted: 0 } },
      { wait_observations: { events: [{ ...consumed, skip_frames: 4 }], omitted: 0 } },
    ]) {
      let rejected = false;
      try { validateCompletedWaits({ ...report, ...changed }, `${name} invalid`); }
      catch { rejected = true; }
      assert(rejected, `${name}: invalid retained wait passed: ${JSON.stringify(changed)}`);
    }
  }
  for (const [description, mutate] of [
    ["slow advance", (report) => { report.wait_generation_observations.events[0].advance_us = 5_000; }],
    ["slow callback", (report) => { report.wait_generation_observations.events[0].callback_interval_us = 50_000; }],
    ["slow remote poll", (report) => { report.wait_generation_observations.events[0].remote_poll_us = 50_000; }],
    ["stalled callback", (report) => { report.callback_intervals.max_us = 500_000; }],
    ["long relay hold", (report) => { report.peak_oldest_queue_age_us = 500_000; }],
    ["mismatched frame lead", (report) => { report.wait_generation_observations.events[0].frames_ahead = 4; }],
    ["missing advance", (report) => { delete report.wait_generation_observations.events[0].advance_us; }],
    ["missing callback interval", (report) => { delete report.wait_generation_observations.events[0].callback_interval_us; }],
    ["missing remote poll", (report) => { delete report.wait_generation_observations.events[0].remote_poll_us; }],
    ["missing callback maximum", (report) => { delete report.callback_intervals.max_us; }],
    ["missing queue age", (report) => { delete report.peak_oldest_queue_age_us; }],
    ["missing frame lead", (report) => { delete report.wait_generation_observations.events[0].frames_ahead; }],
    ["missing skip count", (report) => { delete report.wait_generation_observations.events[0].skip_frames; }],
  ]) {
    const report = structuredClone(reports[0].report);
    mutate(report);
    assert(
      retainedTimingViolations("timing mutation", report).length > 0,
      `retained timing mutation passed: ${description}`,
    );
  }
}

// Bound the first-party holds that could explain the retained correction.
// One frame is about 16.7 ms. A slow advance, callback stall, slow remote
// poll, or relay hold near or above that span would make the wait evidence
// ambiguous. The retained reports stay below these limits.
function retainedTimingViolations(name, report) {
  const limits = {
    generating_advance_us: 100,
    callback_interval_us: 17_700,
    remote_poll_us: 1_000,
    observed_callback_interval_us: 22_600,
    oldest_queue_age_us: 17_500,
  };
  const generation = report.wait_generation_observations.events[0];
  const maxCallback = report.callback_intervals?.max_us;
  const violations = [];
  const requireFinite = (label, value) => {
    if (Number.isFinite(value)) return true;
    violations.push(`${name}: missing ${label}`);
    return false;
  };
  if (
    requireFinite("generating advance", generation.advance_us) &&
    generation.advance_us > limits.generating_advance_us
  ) {
    violations.push(`${name}: generating advance ${generation.advance_us} us`);
  }
  if (
    requireFinite("generating callback interval", generation.callback_interval_us) &&
    generation.callback_interval_us > limits.callback_interval_us
  ) {
    violations.push(`${name}: generating callback interval ${generation.callback_interval_us} us`);
  }
  if (
    requireFinite("generating remote poll", generation.remote_poll_us) &&
    generation.remote_poll_us > limits.remote_poll_us
  ) {
    violations.push(`${name}: generating remote poll ${generation.remote_poll_us} us`);
  }
  if (
    requireFinite("maximum callback interval", maxCallback) &&
    maxCallback > limits.observed_callback_interval_us
  ) {
    violations.push(`${name}: maximum callback interval ${maxCallback} us`);
  }
  if (
    requireFinite("oldest relay queue age", report.peak_oldest_queue_age_us) &&
    report.peak_oldest_queue_age_us > limits.oldest_queue_age_us
  ) {
    violations.push(`${name}: oldest relay queue age ${report.peak_oldest_queue_age_us} us`);
  }
  const leadPresent =
    requireFinite("frames ahead", generation.frames_ahead) &&
    requireFinite("skip frames", generation.skip_frames);
  if (leadPresent && generation.frames_ahead !== generation.skip_frames) {
    violations.push(
      `${name}: frames_ahead ${generation.frames_ahead} != skip_frames ${generation.skip_frames}`,
    );
  }
  return violations;
}

function runHealthGateSelfTests() {
  for (const [stallCount, confirmedFrame, expected] of [
    [0, 600, true],
    [1, 600, true],
    [5, 600, true],
    [12, 600, true],
    [13, 600, false],
    [300, 600, false],
    [1, 0, false],
    [1, 600.5, false],
    [-1, 600, false],
    [1.5, 600, false],
  ]) {
    const report = {
      stall_count: stallCount,
      confirmed_frame: confirmedFrame,
      acceptance_thresholds: expectedThresholds,
    };
    assert(
      stallCountWithinThreshold(report) === expected,
      `stall threshold case ${stallCount}/${confirmedFrame} expected ${expected}`,
    );
  }
  // Issue #639: the run-744 creators and joiner are the documented
  // load-starved shapes the floor must accept; the remaining rows bound the
  // 90%-of-driven-budget acceptance from both sides, including the vacuous
  // runs the floor exists to reject.
  for (const [callbacks, enqueued, sent, expected] of [
    [600, 597, 598, true],
    [600, 618, 619, true],
    [600, 540, 540, true],
    [600, 541, 539, false],
    [600, 539, 600, false],
    [600, 0, 0, false],
    [599, 599, 599, false],
    [0, 0, 0, false],
  ]) {
    const report = {
      active_callback_count: callbacks,
      relay_frames_enqueued_during_run: enqueued,
      client_game_data_sent_during_run: sent,
    };
    assert(
      negativeControlDrainedItsDrivenBudget(report) === expected,
      `driven-budget case ${callbacks}/${enqueued}/${sent} expected ${expected}`,
    );
  }
}

async function waitForGlobal(peer, key, timeout) {
  try {
    await peer.page.waitForFunction((name) => globalThis[name] !== undefined, key, { timeout });
  } catch (error) {
    // A bare Playwright timeout hides why the page never got there (a missing
    // browser feature, a WASM trap, a WebSocket close). Surface whatever the
    // page reported so the CI log alone explains the failure.
    const observed = peer.errors.length > 0 ? peer.errors.join("\n") : "(none captured)";
    throw new Error(
      `${peer.role}: ${key} never appeared within ${timeout}ms; page errors:\n${observed}`,
      { cause: error },
    );
  }
  return peer.page.evaluate((name) => globalThis[name], key);
}

async function persistPeerArtifacts(peer, knownReport) {
  if (!peer) return;
  safeWriteArtifact(`${peer.role}-browser.log`, `${peer.logs.join("\n")}\n`);
  safeWriteArtifact(`${peer.role}-browser-errors.log`, `${peer.errors.join("\n")}\n`);

  let pageSnapshot = null;
  if (peer.page && !peer.page.isClosed()) {
    let snapshotTimer;
    try {
      const snapshotPromise = peer.page.evaluate(() => ({
        url: globalThis.location.href,
        readyState: globalThis.document.readyState,
        roomReady: globalThis.__FORTRESS_ROOM_READY,
        active: globalThis.__FORTRESS_ACTIVE,
        sync: globalThis.__FORTRESS_SYNC,
        diagnostic: globalThis.__FORTRESS_DIAGNOSTIC,
        overflow: globalThis.__FORTRESS_OVERFLOW,
        result: globalThis.__FORTRESS_RESULT,
      }));
      const snapshotTimeout = new Promise((_, reject) => {
        snapshotTimer = setTimeout(
          () => reject(new Error(`${peer.role}: page snapshot timed out`)),
          1_000,
        );
      });
      pageSnapshot = await Promise.race([snapshotPromise, snapshotTimeout]);
    } catch (error) {
      peer.errors.push(`artifact snapshot: ${error.stack ?? error}`);
    } finally {
      clearTimeout(snapshotTimer);
    }
  }
  const partialReport = knownReport ?? pageSnapshot?.result;
  safeWriteArtifact(`${peer.role}-browser-errors.log`, `${peer.errors.join("\n")}\n`);
  safeWriteArtifact(
    `${peer.role}-browser-diagnostics.json`,
    `${JSON.stringify({ role: peer.role, browserPid: peer.pid, page: pageSnapshot }, null, 2)}\n`,
  );
  if (partialReport !== undefined && partialReport !== null) {
    safeWriteArtifact(
      `${peer.role}-partial-report.json`,
      `${JSON.stringify(partialReport, null, 2)}\n`,
    );
  }
}

function safeWriteArtifact(name, contents) {
  try {
    writeFileSync(join(artifactDirectory, name), contents);
  } catch (error) {
    process.stderr.write(`failed to persist ${name}: ${error.stack ?? error}\n`);
  }
}

async function closePeer(peer) {
  if (!peer) return;
  const process = peer.server?.process();
  try {
    await withDeadline((async () => {
      await peer.context?.close().catch(() => {});
      await peer.browser?.close().catch(() => {});
      await peer.server?.close();
    })(), 5_000, `${peer.role}: browser close deadline expired`);
  } catch (error) {
    if (process && process.exitCode === null && process.signalCode === null) process.kill("SIGKILL");
    throw error;
  }
  assert(!process || process.exitCode !== null || process.signalCode !== null, `${peer.role}: browser process survived close`);
}

async function waitForServer() {
  await Promise.race([
    waitForTcp(serverPort, 10_000),
    serverExitObserved.then((exit) => { throw new Error(`server exited before bind: ${JSON.stringify(exit)}`); }),
  ]);
}

function assertServerLive(child, message) {
  assert(child.exitCode === null && child.signalCode === null, message);
}

function observeServer(child) {
  // Each spawn owns its output even if exit precedes the final pipe data.
  const chunks = [];
  const exit = new Promise((accept) => {
    child.once("exit", (code, signal) => accept({ code, signal }));
    child.once("error", (error) => accept({ error: String(error) }));
  });
  const closed = new Promise((accept) => child.once("close", () => accept(exit)));
  child.stdout.on("data", (chunk) => chunks.push(chunk));
  child.stderr.on("data", (chunk) => chunks.push(chunk));
  return { chunks, exit, closed };
}

async function stopServer() {
  if (server.exitCode === null && server.signalCode === null && server.pid) {
    server.kill("SIGTERM");
    let timer;
    try {
      const stopped = await Promise.race([
        serverExitObserved.then(() => true),
        new Promise((accept) => { timer = setTimeout(() => accept(false), 2_000); }),
      ]);
      if (!stopped) {
        server.kill("SIGKILL");
        await withDeadline(serverExitObserved, 2_000, "server kill deadline expired");
      }
    } finally {
      clearTimeout(timer);
    }
  }
  await withDeadline(serverClosedObserved, 2_000, "server stdio close deadline expired");
}

async function runServerLifecycleSelfTests() {
  // An inherited pipe forces a real exit-before-close transition with late data.
  const tail = "process.stdin.resume(); process.stdin.on('end', () => process.stdout.write('old-tail'))";
  const script = `require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(tail)}], { stdio: [3, 1, 2] }); process.stdout.write('old-head', () => process.exit(7))`;
  const oldChild = spawn(process.execPath, ["-e", script], { stdio: ["ignore", "pipe", "pipe", "pipe"] });
  const old = observeServer(oldChild);
  let fresh;
  try {
    assertServerLive(oldChild, "lifecycle control rejects live child");
    let closed = false;
    oldChild.once("close", () => { closed = true; });
    const status = await withDeadline(old.exit, 5_000, "lifecycle control exit deadline expired");
    assert(status.code === 7 && status.signal === null, "lifecycle control lost actual exit status");
    let rejectedExit = false;
    try {
      assertServerLive(oldChild, "exited child");
    } catch {
      rejectedExit = true;
    }
    assert(rejectedExit, "gameplay completion accepted exited child");
    fresh = observeServer(spawn(process.execPath, ["-e", "process.stdout.write('new-output')"], { stdio: ["ignore", "pipe", "pipe"] }));
    const closedAtExit = closed;
    oldChild.stdio[3].end();
    assert(!closedAtExit, "lifecycle control did not exercise exit before close");
    const finalStatus = await withDeadline(old.closed, 5_000, "lifecycle control close deadline expired");
    assert(closed, "server logs finalized before stdio close");
    await withDeadline(fresh.closed, 5_000, "lifecycle control fresh close deadline expired");
    assert(finalStatus === status, "stdio close replaced actual exit status");
    assert(Buffer.concat(old.chunks).toString() === "old-headold-tail", "old server lost late output");
    assert(Buffer.concat(fresh.chunks).toString() === "new-output", "old server output leaked into restarted server");
  } finally {
    if (!oldChild.stdio[3].writableEnded) oldChild.stdio[3].end();
    if (oldChild.exitCode === null && oldChild.signalCode === null) oldChild.kill("SIGKILL");
    await withDeadline(Promise.all([old.closed, fresh?.closed]), 5_000, "lifecycle control cleanup deadline expired");
  }
}

async function withDeadline(promise, milliseconds, message) {
  let timer;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error(message)), milliseconds); }),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

function restartIdentity(report) {
  return Object.fromEntries(["instance_nonce", "player_id", "browser_process_id"].map((key) => [key, report[key]]));
}

function restartIdentityViolations(before, after) {
  const failures = [];
  for (const key of ["instance_nonce", "player_id"]) {
    const oldValues = new Set(before.map((report) => report[key]));
    if (after.some((report) => oldValues.has(report[key]))) failures.push(`reused ${key}`);
  }
  return failures;
}

function runRestartGateSelfTests() {
  const before = [
    { instance_nonce: "old-creator", player_id: "old-player-creator", browser_process_id: 101 },
    { instance_nonce: "old-joiner", player_id: "old-player-joiner", browser_process_id: 102 },
  ];
  const fresh = [
    { instance_nonce: "new-creator", player_id: "new-player-creator", browser_process_id: 201 },
    { instance_nonce: "new-joiner", player_id: "new-player-joiner", browser_process_id: 202 },
  ];
  assert(restartIdentityViolations(before, fresh).length === 0, "restart gate rejects fresh peers");
  const recycledPids = fresh.map((report, index) => ({ ...report, browser_process_id: before[index].browser_process_id }));
  assert(restartIdentityViolations(before, recycledPids).length === 0, "restart gate rejects recycled process IDs after closure");
  for (const key of ["instance_nonce", "player_id"]) {
    for (const oldPeer of before) {
      for (const index of [0, 1]) {
        const reused = fresh.map((report, peerIndex) => peerIndex === index ? { ...report, [key]: oldPeer[key] } : report);
        assert(restartIdentityViolations(before, reused).includes(`reused ${key}`), `restart gate accepts reused ${key}`);
      }
    }
  }
}

function cleanServerEnvironment(port, browserOriginPort) {
  const environment = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("SIGNAL_FISH")) environment[key] = value;
  }
  return {
    ...environment,
    SIGNAL_FISH__PORT: String(port),
    SIGNAL_FISH__SERVER__DRAIN_GRACE_SECS: "1",
    SIGNAL_FISH__LOGGING__LEVEL: "warn",
    SIGNAL_FISH__LOGGING__ENABLE_FILE_LOGGING: "false",
    SIGNAL_FISH__TURN__ENABLED: "false",
    SIGNAL_FISH__SECURITY__REQUIRE_METRICS_AUTH: "false",
    SIGNAL_FISH__SECURITY__ENFORCE_APP_ID_ALLOWLIST: "false",
    SIGNAL_FISH__SECURITY__CORS_ORIGINS: `http://127.0.0.1:${browserOriginPort}`,
    SIGNAL_FISH__PROTOCOL__SDK_COMPATIBILITY__ENFORCE: "false",
  };
}

function freePort() {
  return new Promise((accept, reject) => {
    const socket = net.createServer();
    socket.once("error", reject);
    socket.listen(0, "127.0.0.1", () => {
      const address = socket.address();
      const port = typeof address === "object" && address ? address.port : 0;
      socket.close((error) => (error ? reject(error) : accept(port)));
    });
  });
}

async function waitForTcp(port, timeout) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const connected = await new Promise((accept) => {
      const socket = net.connect({ host: "127.0.0.1", port });
      socket.once("connect", () => {
        socket.destroy();
        accept(true);
      });
      socket.once("error", () => accept(false));
    });
    if (connected) return;
    await new Promise((accept) => setTimeout(accept, 25));
  }
  throw new Error(`server did not bind 127.0.0.1:${port}`);
}

function contentType(path) {
  if (path.endsWith(".html")) return "text/html; charset=utf-8";
  if (path.endsWith(".js")) return "text/javascript; charset=utf-8";
  if (path.endsWith(".wasm")) return "application/wasm";
  if (path.endsWith(".pck")) return "application/octet-stream";
  return "application/octet-stream";
}

function assert(condition, message) {
  if (!condition) throw new Error(message);
}

function assertExactKeys(value, expected, label) {
  assert(value && typeof value === "object" && !Array.isArray(value), `${label}: expected object`);
  const actual = Object.keys(value).sort();
  const wanted = [...expected].sort();
  assert(JSON.stringify(actual) === JSON.stringify(wanted), `${label}: schema keys differ\nactual=${actual}\nexpected=${wanted}`);
}
