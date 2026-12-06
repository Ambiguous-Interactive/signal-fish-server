# Agent CLI installation

The dev container installs Codex, Claude Code, and OpenCode through their
native channels. One project-scoped volume keeps their binaries and native
state across rebuilds.

## Layout

The `${devcontainerId}-agent` volume mounts at `/home/vscode/.agent`:

| Path | Purpose |
| --- | --- |
| `~/.agent/bin` | Codex, Claude, and OpenCode launchers |
| `~/.agent/codex` | `CODEX_HOME` state and standalone releases |
| `~/.agent/claude` | `CLAUDE_CONFIG_DIR` state |
| `~/.agent/claude-versions` | Claude native version directory |
| `~/.agent/opencode` | OpenCode native binary |
| `~/.agent/opencode-data` | OpenCode data and auth database |
| `~/.agent/opencode-state` | OpenCode session state |
| `~/.agent/opencode-config` | OpenCode user configuration |
| `~/.agent/npm-global` | Nanocoder and Z.AI npm globals |
| `~/.agent/state` | Update lock, backup, and version manifest |

The vendor-default paths are symlinked into the volume by the Dockerfile:

```text
~/.local/bin              -> ~/.agent/bin
~/.codex                  -> ~/.agent/codex
~/.claude                 -> ~/.agent/claude
~/.local/share/claude     -> ~/.agent/claude-versions
~/.local/share/opencode   -> ~/.agent/opencode-data
~/.local/state/opencode   -> ~/.agent/opencode-state
~/.config/opencode        -> ~/.agent/opencode-config
~/.opencode               -> ~/.agent/opencode
~/.npm-global             -> ~/.agent/npm-global
```

Baking the links into the image matters: VS Code can start an extension before
`postCreateCommand`, and a real `~/.claude` or `~/.codex` directory created
first must never be replaced by a link.

## Channels

| Tool | Channel | Update |
| --- | --- | --- |
| Codex | Official standalone installer | `codex update` |
| Claude Code | Official native installer | `claude update` (also background auto-update) |
| OpenCode | Official V2 native installer | `opencode upgrade --method curl`, then `opencode service restart` |
| Nanocoder | npm | `npm install -g @nanocollective/nanocoder@latest` |
| Z.AI Vision MCP | npm | `npm install -g @z_ai/mcp-server@latest` |

Codex and Claude verify release checksums in their installers. OpenCode's
native installer relies on HTTPS and npm registry transport; `scripts/agent-cli.sh`
keeps a previous binary and restores it if the updated binary fails its version
check.

The explicit `--method curl` is required because `~/.opencode` is a symlink.
OpenCode detects an install by the executable's real path containing
`.opencode/bin`; the real path is under `~/.agent/opencode`.

## Lifecycle

- `postCreateCommand` prepares the volume, installs missing native CLIs, removes
  old npm copies of Codex/Claude/OpenCode, and installs the npm-only tools.
- `postStartCommand` performs an offline path/version check. It does not install
  or update anything.
- `SIGNAL_FISH_AGENT_AUTOUPDATE=1` opts into the locked updater at launch.
- `SIGNAL_FISH_SKIP_AGENT_REFRESH=1` skips the health check.

## Commands

Inside the container the command is also available as `agent-cli`:

```bash
agent-cli install
agent-cli verify
agent-cli update
agent-cli update --force   # allow OpenCode update while running
agent-cli versions
```

From the repository without the symlink, use `bash scripts/agent-cli.sh` with the
same arguments.

`install` and `update` serialize with `flock`, so a post-create install cannot
race a manual update. `update` calls the vendor updaters, verifies the expected
paths and versions, and restores the previous OpenCode binary on failure.

## VS Code

- Claude Code panel: `claudeCode.claudeProcessWrapper` points at
  `/home/vscode/.local/bin/claude-process-wrapper`. The extension passes its
  bundled CLI path as the first argument; the wrapper drops that path and execs
  the same native `claude` binary as the terminal.
- OpenCode extensions: point their binary-path setting at
  `/home/vscode/.local/bin/opencode`, or rely on PATH.
- Codex extension: it bundles its own CLI. Do not set
  `chatgpt.cliExecutable` for normal use; it is a development-only override.
  The extension still shares `~/.codex` configuration, auth, MCP, and sessions.

## GitHub CLI

The image installs `gh`. Post-create and post-start link
`~/.local/bin/gh` (the durable agent volume) to `.devcontainer/gh-env.sh` and
set git's `github.com` credential helper to that link. Both steps are offline.

On each call, the wrapper reads `GITHUB_PERSONAL_ACCESS_TOKEN` or
`GITHUB_MCP_PAT` from `.env.local` or the environment, with the same resolver
as the GitHub MCP launcher (`.devcontainer/github-token.sh`). It passes the
token to the real `gh` only as `GH_TOKEN`. Nothing is stored, echoed, or
logged. A changed `.env.local` applies to the next `gh` command or `git push`
without a rebuild. An explicit `GH_TOKEN` or `GITHUB_TOKEN` wins.

## Migration

The agent volume starts empty on the first rebuild. In the **old** container,
stage the existing state before rebuilding:

```bash
bash scripts/migrate-agent-state.sh export
```

This writes a gitignored, `0700` `.devcontainer/agent-state-backup/`. Rebuild;
post-create restores the backup into the empty agent volume. After verifying
the new container, remove the credential-bearing backup:

```bash
bash scripts/migrate-agent-state.sh clean
```

The backup covers `~/.codex`, `~/.claude`, `~/.npm-global`, Claude and OpenCode
data/state/config, and `~/.local/bin`. If the old container is already gone,
sign in again instead.

## No version pins

The installers request the native latest channel. Do not add a Codex, Claude,
or OpenCode version to the Dockerfile or lifecycle scripts. Roll back with the
vendor command if a release breaks a workflow.
