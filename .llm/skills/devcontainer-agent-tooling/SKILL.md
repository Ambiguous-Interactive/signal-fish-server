---
name: devcontainer-agent-tooling
description: >-
  Maintain the devcontainer agent-tooling contract: one durable agent volume,
  native Codex/Claude/OpenCode installers and updaters, sudo-free npm for
  Nanocoder/Z.AI, and GitHub/Z.AI MCP wiring for every agent harness. Use when
  touching .devcontainer/, agent CLI installation, or any MCP config file.
---

# Devcontainer Agent Tooling

---

## When to Use

- Editing `.devcontainer/` (Dockerfile, devcontainer.json, post-create.sh,
  post-start.sh, lib-agent-tools.sh)
- Adding, removing, or reconfiguring an agent harness (Codex, Claude Code,
  Copilot, VS Code, OpenCode, Nanocoder) or its MCP servers
- Touching npm global installs, the npm prefix, or GitHub/Z.AI MCP servers
- Diagnosing "devcontainer opens slowly" or "npm install needs sudo"

---

## The Contract (guaranteed on every build/rebuild/launch)

1. **Sudo-free npm**: global installs route through the user-owned prefix
   `NPM_CONFIG_PREFIX=/home/vscode/.npm-global`. The prefix is RUNTIME-ONLY:
   `containerEnv` in `.devcontainer/devcontainer.json` sets it, and
   `configure_user_npm_prefix` re-applies it to `~/.npmrc` + PATH. NEVER export
   it via Dockerfile `ENV` — devcontainer features install in layers appended
   AFTER the Dockerfile, and the nvm-based Node feature aborts its install when
   `NPM_CONFIG_PREFIX` (or `PREFIX`) is set ("nvm is not compatible with the
   NPM_CONFIG_PREFIX environment variable"), failing every image build.
   The root and browser-client `node_modules` named volumes must be writable by
   the remote user. `sudo npm install` (local or global) is always a bug.
2. **One durable agent volume**: `${devcontainerId}-agent` mounts at
   `/home/vscode/.agent`. The Dockerfile pre-creates the target directories as
   `vscode` and symlinks `~/.local/bin`, `~/.codex`, `~/.claude`,
   `~/.local/share/claude`, `~/.local/share/opencode`, `~/.opencode`, and
   `~/.npm-global` into it. Do not replace this with per-vendor volumes or
   create links only in post-create (the editor extensions can race and
   create real directories first).
3. **Native agent CLIs**: Codex uses the standalone installer and
   `codex update`; Claude Code uses the native installer and `claude update`;
   OpenCode V2 uses the native installer and
   `opencode upgrade --method curl` followed by `opencode service restart`
   (the explicit method is required because `~/.opencode` is a symlink).
   Nanocoder and `@z_ai/mcp-server@latest` remain npm-delivered. Never
   reintroduce npm installs of Codex, Claude Code, or OpenCode.
4. **Fast launches**: `post-start.sh` performs only an offline path/version
   health check. Network installs belong to post-create or the explicit
   `scripts/agent-cli.sh update`; `SIGNAL_FISH_AGENT_AUTOUPDATE=1` is the opt-in
   launch update. The npm-only refresh keeps its bulk `npm outdated -g --json`
   fast path and remains offline-safe.
5. **Migration**: the first rebuild starts an empty agent volume. In the old
   container, `scripts/migrate-agent-state.sh export` stages state under the
   gitignored `.devcontainer/agent-state-backup/`; post-create restores it into
   empty targets. `clean` removes the credential-bearing backup after verify.

6. **Fast attach and best effort**: keep `waitFor: updateContentCommand`
   explicit so post-create work runs behind the editor attach point. Every
   step in post-create/post-start warns and continues; a failure must never
   block the container from opening. Bootstrap functions `return`, never
   `exit`. The updater wrapper keeps `flock`, verifies versions, and retains an
   OpenCode backup for rollback.
   Post-start also runs `scripts/dev-storage.py clean --apply` with an eight-second
   timeout before the agent-refresh opt-out. It removes only marker-owned project
   scratch runs. `SIGNAL_FISH_SKIP_STORAGE_CLEANUP=1` disables this independently.
   Shared Docker objects, editor caches, and unmarked build trees stay manual.
   Run disposable build and tool experiments through
   `python3 scripts/dev-storage.py run-scratch -- <command>`. It sets
   `CARGO_TARGET_DIR`, `NESTED_CARGO_TARGET_DIR`, and `TMPDIR` in leased scratch.
   Do not create session-named target trees or leave experiment trees in `/tmp`.
   Keep durable reports outside scratch; successful runs are removed immediately.
   See [storage maintenance](../../../docs/development/devcontainer-storage.md).
7. **GitHub MCP everywhere**: the pinned, checksum-verified
   `github-mcp-server` binary (`ARG GITHUB_MCP_VERSION` in the Dockerfile)
   is wired into every harness below through `.devcontainer/github-mcp.sh`.
   The launcher prefers the `GITHUB_PERSONAL_ACCESS_TOKEN`/`GITHUB_MCP_PAT`
   key in repository `.env.local` over the inherited environment
   (zai-mcp.mjs precedence) and falls back to the inherited value; with
   neither it starts unauthenticated (interactive device flow), so
   credential-free containers never hard-fail. Auth is never stored in
   config. `.devcontainer/github-token.sh` is the one resolver for this
   launcher and for `gh`. The image installs `gh` (devcontainer feature).
   Post-create and post-start, offline, link `~/.local/bin/gh` (durable
   volume) to `.devcontainer/gh-env.sh` and set git's `github.com` credential
   helper to `<link> auth git-credential`. The wrapper reads the token on each
   call and passes it only as `GH_TOKEN` to the real `gh`, so a changed
   `.env.local` applies to the next `gh` or `git push` without a rebuild. An
   explicit `GH_TOKEN` or `GITHUB_TOKEN` wins. No login copy is stored.

8. **Z.AI MCP everywhere**: all frontends invoke `.devcontainer/zai-mcp.mjs`
   over stdio. It parses repository `.env.local` at startup using Node `parseEnv`;
   file keys override inherited credentials, including explicit empty values.
   Missing files/keys fall back to `Z_AI_API_KEY`. Restart MCP servers after key
   changes; no rebuild required. The launcher runs the preinstalled Vision binary
   and uses its bundled MCP SDK for remote HTTP/SSE. Never download at startup.
   `configure-zai-mcp.py` migrates only marker-owned Codex entries to absolute
   launcher paths and preserves custom tables. No keys are stored in config.
   Keep `.env*` out of Docker builds; empty `.env.local` is valid without MCP use.
   `check-zai-mcp.py --live` checks the exact launcher through tools/list.
9. **The image builds and runs in CI**: `.github/workflows/devcontainer-build.yml`
   builds the devcontainer image via `devcontainers/ci` on `.devcontainer/**`
   changes and monthly (upstream base-image/feature drift). Feature installs
   only fail at image-build time, so this is the only check that catches
   devcontainer-only breakage before a developer's local rebuild. It runs the
   real post-start path and `.devcontainer/verify-agent-tooling-runtime.sh` to
   prove sudo-free global npm installation, writable local dependency volumes,
   and tool availability.

| Harness | Config | Key fields |
| --- | --- | --- |
| Codex | `~/.codex/config.toml` (written idempotently) | `[mcp_servers.github]`, `command = "bash"`, `args = ["<devcontainer>/github-mcp.sh", "stdio"]` |
| VS Code + Copilot | `.vscode/mcp.json` | `servers.github`, `bash .devcontainer/github-mcp.sh`, `${env:GITHUB_PERSONAL_ACCESS_TOKEN}` |
| Claude Code | `.mcp.json` | `mcpServers.github`, **`"type": "stdio"`** |
| Nanocoder | `.mcp.json` (same file) | `mcpServers.github`, **`"transport": "stdio"`** |
| OpenCode (V2) | `opencode.json` | `mcp.servers.github`, `"type": "local"`, `command: [...]`, **`environment: { GITHUB_PERSONAL_ACCESS_TOKEN: "{env:GITHUB_PERSONAL_ACCESS_TOKEN}" }`** |

Each config also registers `zai-vision`, `zai-web-search`, `zai-web-reader`,
and `zai-zread`. Local Vision always invokes the preinstalled
`/home/vscode/.npm-global/bin/zai-mcp-server`; do not replace it with `npx`,
which introduces a network/cache dependency during MCP startup.

**OpenCode V2 native config**: `opencode.json` uses the V2 shape — servers
under `mcp.servers`, no V1-only `enabled` key (servers connect unless
`disabled`), and the published `$schema` URL retained. All five servers keep
the default classic MCP handshake: the Z.AI relay's bundled MCP SDK predates
the 2026-07-28 revision, so `protocol: "auto"` probes can never succeed
there and only cost a startup process per relay. Revisit only if Z.AI ships
2026-07-28 support.

**Dual-key invariant**: `.mcp.json` must carry BOTH `type` (Claude Code) and
`transport` (Nanocoder) — dropping either silently unwires one harness.

**OpenCode env pass-through invariant**: observed in issue #496, the
OpenCode-launched `github-mcp-server` fell back to the interactive OAuth
device-authorization flow every session even with
`GITHUB_PERSONAL_ACCESS_TOKEN` present in the container shell, while every
other harness authenticated — so `opencode.json` must forward the token
explicitly via its `environment` map
(`"{env:GITHUB_PERSONAL_ACCESS_TOKEN}"` substitution). Do not rely on
shell-environment inheritance for opencode-launched MCP processes.

---

## Where It Is Enforced

- `tests/agent_tooling_guards.rs` — live-view presence guards in the cargo
  test matrix (all OSes).
- `scripts/check-tooling-parity.sh` — same contract in CI (ci.yml).
- `scripts/validate-ci.sh` — shellchecks `.devcontainer/*.sh` and
  `scripts/agent-cli.sh` on every run.
- `.llm/context.md` — Tooling Parity Rules (Required).

Changing the contract requires updating ALL of the above in the same commit.

---

## Verification

```bash
for script in .devcontainer/*.sh scripts/agent-cli.sh; do bash -n "$script"; done
shellcheck --severity=warning .devcontainer/*.sh scripts/agent-cli.sh
bash scripts/check-tooling-parity.sh
python3 scripts/test_zai_mcp.py
node --test scripts/test-zai-mcp.mjs
cargo nextest run -E 'test(agent_tooling_guards)'
```

For runtime behavior, run `bash scripts/agent-cli.sh verify` (offline) or
`bash scripts/agent-cli.sh update` (network), then
`bash .devcontainer/verify-agent-tooling-runtime.sh`. The runtime check must
prove native CLIs run without nvm on PATH and that the npm fixture installs
globally without sudo.

The full image build (features included) is validated by
`.github/workflows/devcontainer-build.yml`; it is too heavy to run locally on
every change, so rely on it in CI and on the static guards above.

---

## Common Regressions

- Installing or updating an agent CLI in `postStart` → slow open and
  uncontrolled version changes; keep post-start to the offline health check.
- `sudo npm install -g` in scripts or docs → breaks the prefix contract.
- `ENV NPM_CONFIG_PREFIX` (or `ENV PREFIX=`) in `.devcontainer/Dockerfile` →
  the nvm Node feature aborts during image build ("nvm is not compatible with
  the NPM_CONFIG_PREFIX environment variable", exit code 11) and the container
  never starts. The prefix belongs in `containerEnv` only.
- Removing `type` or `transport` from `.mcp.json` → a harness loses GitHub.
- Bypassing `.devcontainer/github-mcp.sh` (launching the bare binary again) →
  an empty harness `GITHUB_PERSONAL_ACCESS_TOKEN` makes the server device-flow
  on every call even when `.env.local` holds `GITHUB_MCP_PAT` (PR #638).
- Deciding a managed-block rewrite by grepping the pre-rewrite file, or
  validating only the second (self-healed) run → one full run loses the
  block (PR #638 review). Decide against the rewritten artifact, and pin
  each legacy shape's FIRST run in `scripts/test_zai_mcp.py`.
- Widening a managed-block strip pattern (greedy `.*` under DOTALL) to span
  sibling blocks → sibling managed blocks are deleted and recreated on every
  post-start. Bound the label class (`zai [a-z ]+ mcp`) and pin run-2==run-3
  convergence separately from run-1 properties (PR #638 review).
- Removing the `environment` pass-through from `opencode.json` → the OpenCode
  GitHub MCP server starts unauthenticated and prompts the OAuth device flow
  every session (issue #496).
- Reintroducing an npm install of Codex, Claude Code, or OpenCode → two
  binaries compete on PATH, the native update path is bypassed, and a rebuild
  can silently fall back to a stale package. Keep one channel per tool; only
  Nanocoder and Z.AI are npm-delivered.
- Pointing `chatgpt.cliExecutable` at the terminal Codex binary → the Codex
  extension treats that setting as development-only and some panel features
  can break. Share `~/.codex` config/auth instead.
- Creating the agent symlinks only in `postCreate` → VS Code can start an
  extension first and create a real `~/.claude`/`~/.codex` directory, which
  the later symlink repair must not overwrite. Bake the links into the image.
- Adding lifecycle-script gates (such as `--allow-scripts`) to the npm
  global installs → npm treats the flag as unknown config and deprecation-
  warns on every install; scripts run by default anyway. Keep the plain
  `npm install --global --include=optional` form.
- Flat `mcp.<name>` entries or the V1-only `enabled` key in `opencode.json` →
  V1 syntax still loads in V2, but the native-V2 guards fail; keep the
  `mcp.servers` grouping.
- Replacing the preinstalled Z.AI Vision command with `npx` → every MCP startup
  can wait on the registry and becomes unreliable offline.
- Hardcoding `Z_AI_API_KEY` or derived authorization headers → leaks a secret;
  use the shared dotenv-aware launcher.
- Removing `waitFor: updateContentCommand` → future default changes can put
  registry work back on the editor attach path.
- Bumping `GITHUB_MCP_VERSION` without fresh SHA256 ARGs → build fails
  checksum verification (that is the supply-chain guard working).
- Bumping the CI `cargo-nextest@` pin without the matching
  `.devcontainer/Dockerfile` pin (or vice versa) → local and hosted lanes
  drift on nextest filter/timeout semantics; the tooling-parity guards fail.
  Bump both in the same commit (issue #597).
- Making post-start fail the container on a network error → violates
  best-effort; warn and continue instead.
- Deleting or skipping `devcontainer-build.yml` → devcontainer-only build
  breakage becomes invisible until someone rebuilds locally.
