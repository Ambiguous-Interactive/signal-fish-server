# GitHub access and credential handling

This companion owns the GitHub authentication and credential-file rules for
every repository agent. The central [context](context.md) keeps a short pointer.

## GitHub Access (Required for All Agents)

- This policy applies to every repository agent entrypoint (Codex, Claude, and
  GitHub Copilot). Authentication comes from the connected VS Code GitHub
  connector/extension session: `.vscode/mcp.json` signs the pinned
  `github-mcp-server` with `GITHUB_PERSONAL_ACCESS_TOKEN` injected through
  `remoteEnv`. If an MCP call surfaces the device-authorization fallback,
  retry through the connector's session rather than treating the prompt as a
  blocker or downgrading to unauthenticated REST reads for write operations.
- Use local `git` for branches, staging, commits, and pushes. Use the
  connected VS Code GitHub extension / GitHub app for pull requests, comments,
  reviewers, review inspection, and every other operation it supports. Fall
  back to `gh` only for a capability the extension/app cannot supply (notably
  detailed Actions logs or GraphQL review-thread operations), and only when an
  authenticated CLI session exists. Never block delivery solely because
  `gh auth status` is unauthenticated while the extension/app and the Git
  remote work.

## Credential and Environment File Handling (Required)

- Never print, `cat`, `grep`, source, or otherwise read `.env.local` or any
  other credential-bearing config file in a session. Tool output is retained,
  and those files contain secrets.
- Let the repository wrappers read credentials in-process. The GitHub MCP
  server reads `.env.local` through `.devcontainer/github-mcp.sh`; `gh` reads
  its own authenticated store.
- If a GitHub MCP write is declined, restart or reconnect the MCP server so
  `.devcontainer/github-mcp.sh` re-reads `.env.local` and regenerates the MCP
  process environment, then retry. Do not ask for a new token, re-authenticate
  git, treat device authorization as the normal path, or use unauthenticated
  access for writes.
- Use an authenticated `gh` session only as the documented fallback. Never
  print `gh` token values, environment dumps, or config file contents.
- Keep secrets out of commands, logs, progress notes, tests, issues, and pull
  requests. Report only whether a credential is present, never its value.
