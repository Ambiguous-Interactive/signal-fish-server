//! Drift guards for the devcontainer agent-tooling contract.
//!
//! The devcontainer promises, on every build/rebuild/launch:
//!   1. A user-owned npm global prefix — `npm install -g` never needs sudo
//!      (the nvm-managed Node under /usr/local/share/nvm is root-owned).
//!      The prefix is RUNTIME-ONLY (containerEnv + configure_user_npm_prefix):
//!      a Dockerfile `ENV NPM_CONFIG_PREFIX` leaks into devcontainer feature
//!      installs, which run in layers appended AFTER the Dockerfile, and nvm
//!      aborts when NPM_CONFIG_PREFIX is set — breaking every image build.
//!   2. Codex, Claude Code, and OpenCode use native installers/updaters backed
//!      by one durable `${devcontainerId}-agent` volume; Nanocoder and the Z.AI
//!      Vision MCP server remain npm-delivered. Post-create installs; post-start
//!      performs only an offline path/version health check.
//!   3. The pinned, checksum-verified GitHub MCP server wired into every
//!      agent harness: Codex (`~/.codex/config.toml`, written idempotently by
//!      `.devcontainer/lib-agent-tools.sh`), VS Code + Copilot
//!      (`.vscode/mcp.json`), Claude Code + Nanocoder (`.mcp.json`), and
//!      OpenCode (`opencode.json`) — all through the dotenv-aware launcher
//!      `.devcontainer/github-mcp.sh`, which prefers the `GITHUB_MCP_PAT` /
//!      `GITHUB_PERSONAL_ACCESS_TOKEN` key in `.env.local` over the inherited
//!      environment (PR #638: an empty harness env var made the server
//!      device-flow on every call while a working key sat in `.env.local`).
//!      The same harnesses receive the official
//!      Z.AI Vision, Web Search, Web Reader, and Zread MCP servers without
//!      storing the Z.AI API key in the repository.
//!   4. Every lifecycle step is best-effort so an optional network/tooling
//!      failure cannot prevent VS Code from attaching to the container.
//!   5. The devcontainer image itself builds in CI
//!      (`.github/workflows/devcontainer-build.yml`): feature installs only
//!      fail at image-build time, so a broken build must surface there, not
//!      the first time a developer rebuilds locally.
//!
//! `scripts/check-tooling-parity.sh` enforces the same contract in CI; these
//! guards run in the cargo test matrix on every OS so the contract cannot
//! silently regress on a machine that skips the script. Presence assertions
//! read the live (comment-stripped) view via `read_live_file`: a
//! commented-out line must never satisfy a guard — see
//! tests/drift_guard_hygiene.rs and .llm/skills/ci-config-live-view-tests/SKILL.md.
//!
//! Cross-harness subtlety encoded below: Nanocoder loads project `.mcp.json`
//! via the `transport` key while Claude Code requires `type`, so the shared
//! committed file must carry BOTH keys — dropping either one silently
//! unwires a whole harness from GitHub. OpenCode has the mirror-image
//! subtlety: observed in issue #496, its `github-mcp-server` fell back to
//! the OAuth device-authorization flow even with the token present in the
//! container shell, so `opencode.json` must forward
//! `GITHUB_PERSONAL_ACCESS_TOKEN` explicitly via its `environment` map.

mod common;

use common::{read_file, read_live_file, repo_root};
use std::path::{Path, PathBuf};

/// Assert every `fragment` occurs in `live`, failing with a message that names
/// the contract (not just the missing token) so the fix is obvious.
fn require_fragments(live: &str, fragments: &[&str], contract: &str) {
    for fragment in fragments {
        assert!(
            live.contains(fragment),
            "{contract}\n\nMissing required fragment: {fragment}\n\n\
             Restore it, or update the devcontainer agent-tooling contract in \
             .llm/context.md (Tooling Parity Rules) deliberately — in the same \
             commit as the behavior change, together with \
             scripts/check-tooling-parity.sh."
        );
    }
}

/// Assert no `fragment` occurs in `content`, failing with a message that names
/// the contract (not just the forbidden token) so the fix is obvious.
///
/// Unlike [`require_fragments`], callers must pass the RAW file content
/// (`common::read_file`, not `read_live_file`): for absence assertions a
/// commented-out occurrence is still a real occurrence worth flagging — see
/// the presence-vs-absence caveat in `common::strip_comment_lines`.
fn forbid_fragments(content: &str, fragments: &[&str], contract: &str) {
    for fragment in fragments {
        assert!(
            !content.contains(fragment),
            "{contract}\n\nForbidden fragment found: {fragment}\n\n\
             Remove it, or update the devcontainer agent-tooling contract in \
             .llm/context.md (Tooling Parity Rules) deliberately — in the same \
             commit as the behavior change, together with \
             scripts/check-tooling-parity.sh."
        );
    }
}

fn read_live(path: &str) -> String {
    let full: PathBuf = repo_root().join(path);
    assert!(
        Path::new(&full).is_file(),
        "Required agent-tooling file is missing: {path}"
    );
    read_live_file(&full)
}

fn read_raw(path: &str) -> String {
    let full: PathBuf = repo_root().join(path);
    assert!(
        Path::new(&full).is_file(),
        "Required agent-tooling file is missing: {path}"
    );
    read_file(&full)
}

/// Extract every `cargo-nextest@<version>` pin from `content` (workflow
/// `tool:` lines and Dockerfile `cargo binstall` list entries). Unpinned
/// forms (`cargo-nextest@latest`, a bare `@`) return nothing: they are the
/// drift this guard exists to catch.
fn cargo_nextest_pins(content: &str) -> Vec<String> {
    content
        .lines()
        .filter_map(|line| {
            let start = line.find("cargo-nextest@")?;
            let version = &line[start + "cargo-nextest@".len()..];
            let end = version
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(version.len());
            let pin = line[start..start + "cargo-nextest@".len() + end].to_string();
            let version = pin["cargo-nextest@".len()..].trim_end_matches('.');
            if version.is_empty() {
                return None;
            }
            Some(pin.trim_end_matches('.').to_string())
        })
        .collect()
}

#[test]
fn npm_global_installs_never_need_sudo() {
    let contract = "Devcontainer npm global installs must be routed through the \
                    user-owned prefix /home/vscode/.npm-global so `npm install -g` \
                    never needs sudo.";

    let devcontainer = read_live(".devcontainer/devcontainer.json");
    require_fragments(
        &devcontainer,
        &[
            "\"NPM_CONFIG_PREFIX\": \"/home/vscode/.npm-global\"",
            "\"postStartCommand\": \"bash .devcontainer/post-start.sh\"",
            "\"GITHUB_PERSONAL_ACCESS_TOKEN\"",
        ],
        contract,
    );

    let dockerfile = read_live(".devcontainer/Dockerfile");
    require_fragments(
        &dockerfile,
        &[
            // Runtime wiring only — see build_time_env_never_breaks_the_nvm_node_feature.
            "ENV PATH=\"/home/vscode/.local/bin:/home/vscode/.npm-global/bin:${PATH}\"",
            "ARG AGENT_HOME=/home/vscode/.agent",
            "ln -s /home/vscode/.agent/npm-global /home/vscode/.npm-global",
        ],
        contract,
    );

    let post_start = read_live(".devcontainer/post-start.sh");
    require_fragments(&post_start, &["configure_user_npm_prefix"], contract);

    let lib = read_live(".devcontainer/lib-agent-tools.sh");
    require_fragments(
        &lib,
        &[
            "prefix=${npm_prefix}",
            "export NPM_CONFIG_PREFIX=\"$npm_prefix\"",
        ],
        contract,
    );

    let post_create = read_live(".devcontainer/post-create.sh");
    require_fragments(
        &post_create,
        &[
            "refresh_agent_npm_tools",
            "node_modules",
            "sudo install -d -m 0755",
        ],
        contract,
    );

    let runtime_check = read_live(".devcontainer/verify-agent-tooling-runtime.sh");
    require_fragments(
        &runtime_check,
        &[
            "npm install --global",
            "$workspace_root/node_modules",
            "$workspace_root/clients/browser/node_modules",
        ],
        contract,
    );
}

#[test]
fn build_time_env_never_breaks_the_nvm_node_feature() {
    let contract = "The devcontainer Dockerfile must never export NPM_CONFIG_PREFIX \
                    (or PREFIX) via ENV: devcontainer features install in layers \
                    appended AFTER the Dockerfile, and the nvm-based Node feature \
                    (ghcr.io/devcontainers/features/node) aborts its install with \
                    \"nvm is not compatible with the \\\"NPM_CONFIG_PREFIX\\\" \
                    environment variable\" when the variable is already set — \
                    failing every no-cache image build with exit code 11. The \
                    user-owned prefix is enforced at runtime only, by \
                    devcontainer.json containerEnv plus configure_user_npm_prefix \
                    in .devcontainer/lib-agent-tools.sh.";

    // Absence assertions read the RAW file: a commented-out `ENV
    // NPM_CONFIG_PREFIX=...` is still a real occurrence worth flagging.
    let dockerfile = read_raw(".devcontainer/Dockerfile");
    forbid_fragments(
        &dockerfile,
        &["ENV NPM_CONFIG_PREFIX", "ENV PREFIX="],
        contract,
    );

    // The runtime halves of the contract must stay in place.
    let devcontainer = read_live(".devcontainer/devcontainer.json");
    require_fragments(
        &devcontainer,
        &["\"NPM_CONFIG_PREFIX\": \"/home/vscode/.npm-global\""],
        contract,
    );
    let lib = read_live(".devcontainer/lib-agent-tools.sh");
    require_fragments(
        &lib,
        &["export NPM_CONFIG_PREFIX=\"$npm_prefix\""],
        contract,
    );
}

#[test]
fn npm_refresh_is_limited_to_tools_without_native_channels() {
    let contract = "Codex, Claude Code, and OpenCode are native. Only \
                    Nanocoder and the Z.AI Vision MCP server may remain on the \
                    npm refresh path, and the refresh must stay on create, not \
                    on every launch.";

    let post_start = read_live(".devcontainer/post-start.sh");
    require_fragments(
        &post_start,
        &[
            "verify_agent_clis",
            "configure_codex_mcp_servers",
            "SIGNAL_FISH_SKIP_AGENT_REFRESH",
        ],
        contract,
    );
    forbid_fragments(
        &read_raw(".devcontainer/post-start.sh"),
        &["refresh_agent_npm_tools", "npm install"],
        contract,
    );

    let lib = read_live(".devcontainer/lib-agent-tools.sh");
    require_fragments(
        &lib,
        &[
            "local binaries=(nanocoder zai-mcp-server)",
            "@nanocollective/nanocoder@latest",
            "@z_ai/mcp-server@latest",
        ],
        contract,
    );
    forbid_fragments(
        &read_raw(".devcontainer/lib-agent-tools.sh"),
        &[
            "@openai/codex@latest",
            "@opencode/cli@latest",
            "migrate_opencode_to_v2",
        ],
        contract,
    );
}

#[test]
fn agent_clis_use_native_channels_and_one_durable_volume() {
    let contract = "Codex, Claude Code, and OpenCode must use their native \
                    installers and updaters, backed by one durable \
                    ${devcontainerId}-agent volume mounted at \
                    /home/vscode/.agent. The vendor default paths must be \
                    symlinked into that volume so the CLIs and VS Code \
                    extensions resolve the same installed state.";

    let devcontainer = read_live(".devcontainer/devcontainer.json");
    require_fragments(
        &devcontainer,
        &[
            "source=${devcontainerId}-agent,target=/home/vscode/.agent,type=volume",
            "\"CLAUDE_CONFIG_DIR\": \"/home/vscode/.claude\"",
            "\"CODEX_HOME\": \"/home/vscode/.codex\"",
            "\"claudeCode.claudeProcessWrapper\": \"/home/vscode/.local/bin/claude-process-wrapper\"",
        ],
        contract,
    );

    let dockerfile = read_live(".devcontainer/Dockerfile");
    require_fragments(
        &dockerfile,
        &[
            "AGENT_HOME=/home/vscode/.agent",
            "ln -s /home/vscode/.agent/bin /home/vscode/.local/bin",
            "ln -s /home/vscode/.agent/codex /home/vscode/.codex",
            "ln -s /home/vscode/.agent/claude /home/vscode/.claude",
            "ln -s /home/vscode/.agent/claude-versions /home/vscode/.local/share/claude",
            "ln -s /home/vscode/.agent/opencode-data /home/vscode/.local/share/opencode",
            "ln -s /home/vscode/.agent/opencode-state /home/vscode/.local/state/opencode",
            "ln -s /home/vscode/.agent/opencode-config /home/vscode/.config/opencode",
            "ln -s /home/vscode/.agent/opencode /home/vscode/.opencode",
            "ln -s /home/vscode/.agent/npm-global /home/vscode/.npm-global",
            "COPY --chown=vscode:vscode .devcontainer/claude-process-wrapper.sh",
        ],
        contract,
    );
    require_fragments(
        &read_live(".devcontainer/claude-process-wrapper.sh"),
        &[
            "resources/native-binary/claude",
            "shift",
            "exec \"$native_claude\" \"$@\"",
        ],
        contract,
    );
    forbid_fragments(
        &read_raw(".devcontainer/Dockerfile"),
        &["ENV NPM_CONFIG_PREFIX", "ENV PREFIX="],
        contract,
    );

    let lib = read_live(".devcontainer/lib-agent-tools.sh");
    require_fragments(
        &lib,
        &[
            "install_codex_native",
            "install_claude_native",
            "install_opencode_native",
            "install_agent_clis_locked",
            "install_claude_process_wrapper",
            "prepare_agent_home",
            "verify_agent_clis",
            "migrate_agent_npm_packages",
            "$AGENT_BIN/agent-cli",
            "codex update",
            "claude update",
            "opencode upgrade --method curl",
            "opencode service restart",
            "elif ! opencode service restart",
            "opencode_upgrade_failed",
            "restoring the previous binary",
            "flock",
            "@nanocollective/nanocoder@latest",
            "@z_ai/mcp-server@latest",
        ],
        contract,
    );
    forbid_fragments(
        &read_raw(".devcontainer/lib-agent-tools.sh"),
        &[
            "@openai/codex@latest",
            "@opencode/cli@latest",
            "migrate_opencode_to_v2",
        ],
        contract,
    );
    forbid_fragments(
        &read_raw(".devcontainer/verify-agent-tooling-runtime.sh"),
        &["|| true"],
        contract,
    );

    let post_create = read_live(".devcontainer/post-create.sh");
    require_fragments(
        &post_create,
        &["prepare_agent_home", "install_agent_clis_locked"],
        contract,
    );
    require_fragments(
        &read_live("scripts/agent-cli.sh"),
        &["install_agent_clis_locked", "refresh_agent_npm_tools"],
        contract,
    );

    let post_start = read_live(".devcontainer/post-start.sh");
    require_fragments(
        &post_start,
        &["verify_agent_clis", "SIGNAL_FISH_SKIP_AGENT_REFRESH"],
        contract,
    );
    forbid_fragments(
        &read_raw(".devcontainer/post-start.sh"),
        &["npm install", "refresh_agent_npm_tools"],
        contract,
    );
}

#[test]
fn github_cli_auto_wires_from_the_env_file_without_printing_it() {
    let contract = "The GitHub CLI and git's github.com credentials must use the \
                    same environment/.env.local resolver as the GitHub MCP \
                    launcher, on each use. The token goes only into the real gh's \
                    environment: never echoed, logged, or stored. Post-create and \
                    post-start regenerate the wiring offline, and the runtime check \
                    proves the wrapper, the git helper, and gh itself.";

    require_fragments(
        &read_live(".devcontainer/github-token.sh"),
        &[
            "github_token_from_env_or_file",
            "GITHUB_MCP_PAT",
            ".env.local",
            "parseEnv",
            ".find((value)",
        ],
        contract,
    );
    require_fragments(
        &read_live(".devcontainer/gh-env.sh"),
        &["github-token.sh", "export GH_TOKEN", "exec \"$real_gh\""],
        contract,
    );
    let index = std::process::Command::new("git")
        .args(["ls-files", "-s", "--", ".devcontainer/gh-env.sh"])
        .current_dir(repo_root())
        .output()
        .expect("run git ls-files");
    assert!(
        String::from_utf8_lossy(&index.stdout).starts_with("100755 "),
        "{contract}\n\n.devcontainer/gh-env.sh must be committed as 100755: \
         ~/.local/bin/gh links to it and runs it directly.\n\
         Fix: git update-index --chmod=+x .devcontainer/gh-env.sh"
    );
    require_fragments(
        &read_live(".devcontainer/lib-agent-tools.sh"),
        &[
            "github-token.sh",
            "wire_github_cli",
            "gh-env.sh",
            "auth git-credential",
        ],
        contract,
    );
    // A stored login would pin a copy of the token that goes stale.
    forbid_fragments(
        &read_raw(".devcontainer/lib-agent-tools.sh"),
        &["gh auth login", "gh auth setup-git", "configure_github_cli"],
        contract,
    );
    for hook in [
        ".devcontainer/post-create.sh",
        ".devcontainer/post-start.sh",
    ] {
        require_fragments(&read_live(hook), &["wire_github_cli"], contract);
    }
    require_fragments(
        &read_live(".devcontainer/devcontainer.json"),
        &["ghcr.io/devcontainers/features/github-cli:1"],
        contract,
    );
    require_fragments(
        &read_live(".devcontainer/verify-agent-tooling-runtime.sh"),
        &[
            "gh-env.sh",
            "gh --version",
            "auth git-credential",
            "gh auth status --hostname github.com",
        ],
        contract,
    );
}

/// Find `name` on this test process's PATH.
#[cfg(unix)]
fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

/// Run `command` with only the given environment, so no inherited token,
/// git config, or system `gh` can leak into a case.
#[cfg(unix)]
fn run_isolated(
    mut command: std::process::Command,
    home: &Path,
    path: &str,
    extra_env: &[(&str, &str)],
    stdin: &str,
) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;

    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", path)
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(extra_env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn isolated command");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for isolated command")
}

#[cfg(unix)]
#[test]
fn gh_wrapper_and_git_helper_read_the_env_file_on_each_use() {
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;

    let temp = common::unique_temp_dir("gh-env");
    let devcontainer = temp.path().join("repo/.devcontainer");
    fs::create_dir_all(&devcontainer).expect("create .devcontainer");
    for name in ["gh-env.sh", "github-token.sh", "lib-agent-tools.sh"] {
        fs::copy(
            repo_root().join(".devcontainer").join(name),
            devcontainer.join(name),
        )
        .unwrap_or_else(|error| panic!("copy {name}: {error}"));
    }
    // Drop the exec bit, as a checkout without file modes can.
    // wire_github_cli must restore it.
    fs::set_permissions(
        devcontainer.join("gh-env.sh"),
        fs::Permissions::from_mode(0o644),
    )
    .expect("drop the wrapper exec bit");
    let env_file = temp.path().join("repo/.env.local");

    // The stub stands in for the real gh and reports only the GH_TOKEN it got.
    let real_bin = temp.path().join("real-bin");
    common::write_file(
        &real_bin.join("gh"),
        "#!/bin/sh\n\
         if [ \"$1 $2\" = 'auth git-credential' ]; then\n\
         \x20 cat >/dev/null\n\
         \x20 printf 'username=x-access-token\\npassword=%s\\n' \"${GH_TOKEN-}\"\n\
         else\n\
         \x20 printf '%s\\n' \"${GH_TOKEN-<unset>}\"\n\
         fi\n",
    );
    fs::set_permissions(real_bin.join("gh"), fs::Permissions::from_mode(0o755))
        .expect("make the stub executable");

    let home = temp.path().join("home");
    let link = home.join(".local/bin/gh");
    let link_dir = link
        .parent()
        .expect("link has a parent")
        .display()
        .to_string();
    let base_path = format!("{link_dir}:{}:/usr/bin:/bin", real_bin.display());

    // Wiring twice must leave one link and exactly one helper pair per host.
    let mut wire = common::bash_command();
    wire.args([
        "-c",
        "source \"$1/lib-agent-tools.sh\" && wire_github_cli && wire_github_cli",
        "wire",
    ])
    .arg(&devcontainer);
    let wired = run_isolated(wire, &home, &base_path, &[], "");
    assert!(
        wired.status.success(),
        "wire_github_cli failed: {}",
        String::from_utf8_lossy(&wired.stdout)
    );
    assert_eq!(
        fs::canonicalize(&link).expect("the gh link resolves"),
        fs::canonicalize(devcontainer.join("gh-env.sh")).expect("wrapper path"),
        "~/.local/bin/gh must link to .devcontainer/gh-env.sh"
    );
    let expected_helper = format!("!{} auth git-credential", link.display());
    for host in ["github.com", "gist.github.com"] {
        let mut get = Command::new("git");
        get.args([
            "config",
            "--global",
            "--get-all",
            &format!("credential.https://{host}.helper"),
        ]);
        let helpers = run_isolated(get, &home, &base_path, &[], "");
        assert_eq!(
            String::from_utf8_lossy(&helpers.stdout),
            format!("\n{expected_helper}\n"),
            "git must clear inherited helpers, then use the wrapper for {host}"
        );
    }

    // Cover the Node parseEnv path and the shell fallback parser.
    let mut paths = vec![base_path.clone()];
    if let Some(node) = find_on_path("node") {
        let node_dir = node.parent().expect("node has a parent");
        paths.push(format!("{base_path}:{}", node_dir.display()));
    }
    struct TokenCase {
        name: &'static str,
        file: Option<&'static str>,
        env: &'static [(&'static str, &'static str)],
        expected: &'static str,
    }
    let cases = [
        TokenCase {
            name: "the file key wins over the environment",
            file: Some("GITHUB_PERSONAL_ACCESS_TOKEN=\"file-token\" # note\n"),
            env: &[("GITHUB_PERSONAL_ACCESS_TOKEN", "env-token")],
            expected: "file-token",
        },
        TokenCase {
            name: "GITHUB_MCP_PAT in the file is accepted",
            file: Some("GITHUB_MCP_PAT=pat-token\n"),
            env: &[],
            expected: "pat-token",
        },
        TokenCase {
            name: "the environment is the fallback",
            file: None,
            env: &[("GITHUB_MCP_PAT", "env-pat")],
            expected: "env-pat",
        },
        TokenCase {
            name: "no token leaves GH_TOKEN unset",
            file: None,
            env: &[],
            expected: "<unset>",
        },
        TokenCase {
            name: "an explicit GH_TOKEN wins",
            file: Some("GITHUB_PERSONAL_ACCESS_TOKEN=file-token\n"),
            env: &[("GH_TOKEN", "caller-token")],
            expected: "caller-token",
        },
    ];
    for path in &paths {
        for case in &cases {
            match case.file {
                Some(content) => fs::write(&env_file, content).expect("write .env.local"),
                None => {
                    let _ = fs::remove_file(&env_file);
                }
            }
            let output = run_isolated(Command::new(&link), &home, path, case.env, "");
            assert!(
                output.status.success(),
                "{}: gh wrapper failed: {}",
                case.name,
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                case.expected,
                "{} (PATH={path})",
                case.name
            );
        }
    }

    // A changed .env.local applies to the next call and to git push.
    fs::write(&env_file, "GITHUB_PERSONAL_ACCESS_TOKEN=first-token\n").expect("write");
    let first = run_isolated(Command::new(&link), &home, &base_path, &[], "");
    assert_eq!(String::from_utf8_lossy(&first.stdout).trim(), "first-token");
    fs::write(&env_file, "GITHUB_PERSONAL_ACCESS_TOKEN=second-token\n").expect("write");
    let mut fill = Command::new("git");
    fill.args(["credential", "fill"]);
    let filled = run_isolated(
        fill,
        &home,
        &base_path,
        &[],
        "protocol=https\nhost=github.com\n\n",
    );
    assert!(
        filled.status.success(),
        "git credential fill failed: {}",
        String::from_utf8_lossy(&filled.stderr)
    );
    assert!(
        String::from_utf8_lossy(&filled.stdout).contains("password=second-token\n"),
        "git must read the current .env.local token through the wrapper"
    );

    // With no real gh, the wrapper must fail clearly instead of calling itself.
    let tools = temp.path().join("tools");
    fs::create_dir_all(&tools).expect("create tools dir");
    for tool in ["bash", "readlink", "dirname"] {
        let target = find_on_path(tool)
            .or_else(|| Some(Path::new("/usr/bin").join(tool)).filter(|path| path.is_file()))
            .unwrap_or_else(|| panic!("{tool} is required for this test"));
        symlink(target, tools.join(tool)).expect("link tool");
    }
    let missing = run_isolated(
        Command::new(&link),
        &home,
        &format!("{link_dir}:{}", tools.display()),
        &[],
        "",
    );
    assert_eq!(missing.status.code(), Some(127), "a missing gh exits 127");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("GitHub CLI is not installed"),
        "a missing gh must name the fix: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
}

#[test]
fn first_rebuild_agent_state_migration_is_available() {
    let contract = "The first rebuild replaces the old container home with a new \
                    empty agent volume. A gitignored, 0700 workspace backup must \
                    let users stage the old .codex/.claude/npm/OpenCode state \
                    before removal, and post-create must restore it into an \
                    empty agent volume.";

    let script = read_live("scripts/migrate-agent-state.sh");
    require_fragments(
        &script,
        &[
            "export_state",
            "restore_agent_state_backup",
            "chmod 0700",
            "clean",
        ],
        contract,
    );
    require_fragments(
        &read_live(".devcontainer/lib-agent-tools.sh"),
        &["restore_agent_state_backup", "migrated-from-backup"],
        contract,
    );
    require_fragments(
        &read_live(".gitignore"),
        &[".devcontainer/agent-state-backup/"],
        contract,
    );
    require_fragments(
        &read_live(".dockerignore"),
        &[".devcontainer/agent-state-backup/"],
        contract,
    );
}

#[test]
fn scratch_cleanup_is_bounded_and_independent_of_agent_refresh() {
    let live = read_live(".devcontainer/post-start.sh");
    require_fragments(
        &live,
        &[
            "SIGNAL_FISH_SKIP_STORAGE_CLEANUP",
            "timeout 8s python3 \"$SCRIPT_DIR/../scripts/dev-storage.py\" clean --apply",
        ],
        "Post-start must bound cleanup to owned scratch data and keep attach best-effort.",
    );
    let cleanup = live.find("SIGNAL_FISH_SKIP_STORAGE_CLEANUP").unwrap();
    let refresh = live.find("SIGNAL_FISH_SKIP_AGENT_REFRESH").unwrap();
    assert!(
        cleanup < refresh,
        "Skipping agent refresh must not skip scratch cleanup"
    );
}

#[test]
fn zai_mcp_suite_is_wired_to_every_harness() {
    let contract = "Every supported agent harness must receive the official Z.AI \
                    Vision, Web Search, Web Reader, and Zread MCP servers. The \
                    API key must come from Z_AI_API_KEY in the environment, \
                    never from committed configuration.";

    let devcontainer = read_live(".devcontainer/devcontainer.json");
    require_fragments(
        &devcontainer,
        &[
            "\"Z_AI_API_KEY\"",
            "\"Z_AI_MODE\": \"ZAI\"",
            "\"--env-file\"",
            "${localWorkspaceFolder}/.env.local",
            "${containerEnv:Z_AI_API_KEY:}",
        ],
        contract,
    );

    for path in [".vscode/mcp.json", ".mcp.json", "opencode.json"] {
        require_fragments(
            &read_live(path),
            &[
                "zai-vision",
                "zai-web-search",
                "zai-web-reader",
                "zai-zread",
                "zai-mcp.mjs",
            ],
            contract,
        );
    }
    // OpenCode V2 groups servers under mcp.servers; the four Z.AI entries must
    // live inside that map, not directly under mcp (the V1 layout).
    require_fragments(
        &read_live("opencode.json"),
        &[
            "\"servers\"",
            "zai-vision",
            "zai-web-search",
            "zai-web-reader",
            "zai-zread",
        ],
        contract,
    );
    require_fragments(
        &read_live(".devcontainer/lib-agent-tools.sh"),
        &["configure_codex_mcp_servers", "configure-zai-mcp.py"],
        contract,
    );
    require_fragments(
        &read_live(".devcontainer/zai-mcp.mjs"),
        &[
            "../.env.local",
            "parseEnv",
            "values.Z_AI_API_KEY ?? environment.Z_AI_API_KEY",
            "/home/vscode/.npm-global/bin/zai-mcp-server",
            "https://api.z.ai/api/mcp/web_search_prime/mcp",
            "https://api.z.ai/api/mcp/web_reader/mcp",
            "https://api.z.ai/api/mcp/zread/mcp",
        ],
        contract,
    );
}

#[test]
fn opencode_config_is_native_v2() {
    let contract = "opencode.json must use the native OpenCode V2 config shape: \
                    servers grouped under mcp.servers (V2 does not place server \
                    names directly under mcp), the V1-only `enabled` key absent \
                    (V2 inverts it as `disabled`, defaulting to enabled), and \
                    the published $schema URL retained for editor integration. \
                    Servers keep the default classic MCP handshake: the Z.AI \
                    relay's bundled MCP SDK predates the 2026-07-28 revision, \
                    so a `protocol: \"auto\"` probe can never succeed there and \
                    only costs a startup process per relay; revisit only if \
                    Z.AI ships 2026-07-28 support.";

    let opencode = read_live("opencode.json");
    require_fragments(
        &opencode,
        &[
            "\"$schema\": \"https://opencode.ai/config.json\"",
            "\"mcp\"",
            "\"servers\"",
        ],
        contract,
    );
    // Five servers total — github plus the four Z.AI relays — and every one
    // of them is a local stdio command in this harness.
    for server in [
        "github",
        "zai-vision",
        "zai-web-search",
        "zai-web-reader",
        "zai-zread",
    ] {
        require_fragments(&opencode, &[&format!("\"{server}\"")], contract);
    }
    assert_eq!(
        opencode.matches("\"type\": \"local\"").count(),
        5,
        "{contract}\n\nExpected exactly five local stdio servers in opencode.json."
    );
    // Absence reads the RAW file: a commented-out V1 leftover is still a real
    // occurrence worth flagging.
    forbid_fragments(
        &read_raw("opencode.json"),
        &["\"enabled\"", "\"protocol\""],
        contract,
    );
}

#[test]
fn lifecycle_tooling_failures_never_block_container_attach() {
    let contract = "Optional devcontainer setup and refresh steps must be guarded \
                    at the lifecycle-script top level so a transient registry, \
                    filesystem, or tooling failure cannot prevent VS Code from \
                    attaching or skip later setup steps.";

    let post_create = read_live(".devcontainer/post-create.sh");
    require_fragments(
        &post_create,
        &[
            "if ! prepare_worktree_cache_dirs; then",
            "if ! configure_git_safe_directory; then",
            "if ! configure_codex_mcp_servers; then",
            "if ! verify_required_rust_tools; then",
            "if ! make_project_scripts_executable; then",
        ],
        contract,
    );

    let post_start = read_live(".devcontainer/post-start.sh");
    require_fragments(
        &post_start,
        &[
            "if ! configure_codex_mcp_servers; then",
            "if ! verify_agent_clis; then",
        ],
        contract,
    );
}

#[test]
fn post_start_is_an_offline_agent_health_check() {
    let contract = "Post-start must perform only an offline path/version \
                    health check. Installs and updates belong to post-create or \
                    the explicit scripts/agent-cli.sh command; an unconditional \
                    npm reinstall or a network probe on every launch regresses \
                    container open time and can change tool versions under a \
                    running session.";

    let post_start = read_live(".devcontainer/post-start.sh");
    require_fragments(
        &post_start,
        &[
            "verify_agent_clis",
            "SIGNAL_FISH_SKIP_AGENT_REFRESH",
            "SIGNAL_FISH_AGENT_AUTOUPDATE",
            "post-start performs no installs",
        ],
        contract,
    );
    forbid_fragments(
        &read_raw(".devcontainer/post-start.sh"),
        &[
            "npm install",
            "npm outdated",
            "curl ",
            "refresh_agent_npm_tools",
            "configure_github_cli",
            "gh auth",
        ],
        contract,
    );

    let lib = read_live(".devcontainer/lib-agent-tools.sh");
    require_fragments(
        &lib,
        &[
            "npm_registry_latest_version",
            "npm_global_installed_version",
            "npm outdated --global --json",
            "skipping reinstall",
            "Registry unreachable; keeping installed",
            "skipping install (rerun post-create when online)",
        ],
        contract,
    );
}

#[test]
fn github_mcp_server_is_pinned_and_checksum_verified() {
    let contract = "The GitHub MCP server binary must be pinned \
                    (ARG GITHUB_MCP_VERSION) and checksum-verified for both \
                    architectures in .devcontainer/Dockerfile, installed to \
                    /usr/local/bin, and smoke-checked at build time.";

    let dockerfile = read_live(".devcontainer/Dockerfile");
    require_fragments(
        &dockerfile,
        &[
            "ARG GITHUB_MCP_VERSION=",
            "ARG GITHUB_MCP_X86_64_SHA256=",
            "ARG GITHUB_MCP_ARM64_SHA256=",
            "install -m 0755 github-mcp-server /usr/local/bin/github-mcp-server",
            "github-mcp-server --version",
        ],
        contract,
    );
}

#[test]
fn cargo_nextest_pin_matches_the_ci_lanes() {
    let contract = "The devcontainer must install cargo-nextest at the exact \
                    version the CI lanes pin: .config/nextest.toml encodes \
                    per-profile timeout and filter semantics that drift \
                    between nextest versions (issue #597).";

    let workflows = [
        ".github/workflows/ci.yml",
        ".github/workflows/mutation.yml",
        ".github/workflows/verification-nightly.yml",
    ];
    let mut pins: Vec<String> = Vec::new();
    for path in workflows {
        let found = cargo_nextest_pins(&read_live(path));
        assert!(
            !found.is_empty(),
            "{path} must pin cargo-nextest@<version>: an unpinned lane \
             drifts .config/nextest.toml timeout and filter semantics"
        );
        pins.extend(found);
    }
    pins.sort();
    pins.dedup();
    assert_eq!(
        pins.len(),
        1,
        "all CI lanes must pin the same cargo-nextest version, found: {pins:?}"
    );

    let dockerfile = read_live(".devcontainer/Dockerfile");
    require_fragments(&dockerfile, &[&pins[0]], contract);
}

#[test]
fn amd64_binstall_fails_fast_instead_of_doomed_musl_source_compiles() {
    let contract = "cargo-binstall resolves releases through the unauthenticated \
                    GitHub API. A degraded API response must fail fast on amd64: \
                    every amd64-musl tool in the binstall list has a prebuilt \
                    artifact (GitHub release or QuickInstall), while the \
                    source-compile fallback is doomed on this image — a musl \
                    build of an OpenSSL-dependent crate (e.g. cargo-tarpaulin) \
                    dies on openssl-sys after several wasted minutes (issue \
                    #599). arm64 keeps the source-compile fallback: some tools \
                    (cargo-watch) ship no aarch64-musl release artifact.";

    let dockerfile = read_live(".devcontainer/Dockerfile");
    require_fragments(
        &dockerfile,
        &[
            // amd64 arm disables the source-compile strategy outright.
            "amd64) cargo_binstall_target=\"x86_64-unknown-linux-musl\"; \
             binstall_args+=(--disable-strategies compile) ;;",
            // arm64 arm keeps the default strategies (compile fallback intact).
            "arm64) cargo_binstall_target=\"aarch64-unknown-linux-musl\" ;;",
            // The invocation must actually forward the per-arch strategy args.
            "cargo binstall --no-confirm --locked --target \
             \"$cargo_binstall_target\" \"${binstall_args[@]}\"",
        ],
        contract,
    );

    // Exactly one --disable-strategies occurrence: the per-arch amd64 arm. An
    // unconditional flag on the invocation line would disable arm64's
    // source-compile fallback, which cargo-watch still needs.
    assert_eq!(
        dockerfile.matches("--disable-strategies").count(),
        1,
        "{contract}\n\n--disable-strategies must appear exactly once (the amd64 \
         case arm); extra occurrences would also strip arm64's fallback."
    );
}

#[test]
fn every_harness_is_wired_to_the_github_mcp_server() {
    let contract = "Every agent harness must be wired to the pinned GitHub MCP \
                    server binary (github-mcp-server) through the dotenv-aware \
                    launcher (.devcontainer/github-mcp.sh), authenticated from \
                    .env.local or the environment (GITHUB_PERSONAL_ACCESS_TOKEN), \
                    never a stored token.";

    let vscode = read_live(".vscode/mcp.json");
    require_fragments(
        &vscode,
        &[
            "\"github\"",
            "github-mcp.sh",
            "${env:GITHUB_PERSONAL_ACCESS_TOKEN}",
        ],
        contract,
    );

    let claude_nanocoder = read_live(".mcp.json");
    require_fragments(
        &claude_nanocoder,
        &[
            "\"github\"",
            "github-mcp.sh",
            // Claude Code requires `type`; Nanocoder requires `transport`.
            "\"type\": \"stdio\"",
            "\"transport\": \"stdio\"",
            "${GITHUB_PERSONAL_ACCESS_TOKEN:-}",
        ],
        contract,
    );

    let opencode = read_live("opencode.json");
    require_fragments(
        &opencode,
        &[
            // V2 groups servers under mcp.servers; a server name directly
            // under mcp is the V1 layout.
            "\"servers\"",
            "\"github\"",
            "github-mcp.sh",
            "\"type\": \"local\"",
            // Observed in #496: the opencode-launched server device-flowed
            // even with the token in the container shell — the pass-through
            // is mandatory, shell inheritance cannot be relied on.
            "\"environment\"",
            "\"GITHUB_PERSONAL_ACCESS_TOKEN\": \"{env:GITHUB_PERSONAL_ACCESS_TOKEN}\"",
        ],
        contract,
    );

    // The launcher shares the one resolver with the gh wrapper: file key first,
    // inherited env second. The pinned binary is reached only through `exec`
    // so no extra shell process outlives the handshake.
    require_fragments(
        &read_live(".devcontainer/github-mcp.sh"),
        &[
            "github-token.sh",
            "github_token_from_env_or_file",
            "export GITHUB_PERSONAL_ACCESS_TOKEN=",
            "exec github-mcp-server",
        ],
        contract,
    );

    let lib = read_live(".devcontainer/lib-agent-tools.sh");
    require_fragments(
        &lib,
        &[
            "configure_codex_github_mcp",
            "[mcp_servers.github]",
            "command = \"bash\"",
            "github-mcp.sh",
            "args = [\"${AGENT_TOOLS_LIB_DIR}/github-mcp.sh\", \"stdio\"]",
            "migrate_managed_github_env",
            "env_vars = [\"GITHUB_PERSONAL_ACCESS_TOKEN\"]",
        ],
        contract,
    );
}

#[test]
fn ci_enforces_the_agent_tooling_contract() {
    let contract = "CI must keep enforcing the agent-tooling contract even when \
                    the cargo test matrix is skipped: \
                    scripts/check-tooling-parity.sh (run by ci.yml) must cover the \
                    agent CLIs, the fast-path refresh, the shared .mcp.json dual \
                    keys, OpenCode local wiring (including the GitHub token \
                    environment pass-through), and shellcheck coverage of the \
                    devcontainer lifecycle scripts (scripts/validate-ci.sh).";

    let parity = read_live("scripts/check-tooling-parity.sh");
    require_fragments(
        &parity,
        &[
            ".devcontainer/lib-agent-tools.sh",
            "install_codex_native",
            "install_claude_native",
            "install_opencode_native",
            "verify_agent_clis",
            "opencode upgrade --method curl",
            "\"transport\": \"stdio\"",
            "\"type\": \"local\"",
            "\"GITHUB_PERSONAL_ACCESS_TOKEN\": \"{env:GITHUB_PERSONAL_ACCESS_TOKEN}\"",
            "github-mcp.sh",
            "@z_ai/mcp-server@latest",
            "for endpoint in web_search_prime web_reader zread",
            "https://api.z.ai/api/mcp/$endpoint/mcp",
            "verify-agent-tooling-runtime.sh",
            ".devcontainer/*.sh",
            "scripts/agent-cli.sh",
            // The flipped npm-prefix guard lives in the parity script too.
            "ENV NPM_CONFIG_PREFIX",
        ],
        contract,
    );

    let validate_ci = read_live("scripts/validate-ci.sh");
    require_fragments(&validate_ci, &[".devcontainer/*.sh"], contract);
}

#[test]
fn ci_builds_the_devcontainer_image() {
    let contract = "The devcontainer image must be built in CI \
                    (.github/workflows/devcontainer-build.yml): devcontainer \
                    features only fail at image-build time, and no other workflow \
                    builds this image, so deleting the workflow makes devcontainer \
                    breakage invisible until a developer rebuilds locally \
                    (e.g. the nvm/NPM_CONFIG_PREFIX feature-install failure).";

    let workflow = read_live(".github/workflows/devcontainer-build.yml");
    require_fragments(
        &workflow,
        &[
            "devcontainers/ci@",
            "push: never",
            "'.devcontainer/**'",
            "cron:",
            "node --version",
            "/home/vscode/.npm-global",
            "/home/vscode/.agent",
            "agent volume owner",
            "agent symlink layout verified",
            "verify-agent-tooling-runtime.sh",
        ],
        contract,
    );

    let runtime_check = read_live(".devcontainer/verify-agent-tooling-runtime.sh");
    require_fragments(
        &runtime_check,
        &[
            "npm install --global",
            "for command_name in codex claude opencode",
            "agent_home=\"/home/vscode/.agent\"",
            "zai-mcp-server",
            "scripts/test_zai_mcp.py",
        ],
        contract,
    );

    // The parity script must pin the workflow's existence so the two guards
    // fail together and cannot drift apart.
    let parity = read_live("scripts/check-tooling-parity.sh");
    require_fragments(
        &parity,
        &["devcontainer-build.yml", "devcontainers/ci@"],
        contract,
    );
}
