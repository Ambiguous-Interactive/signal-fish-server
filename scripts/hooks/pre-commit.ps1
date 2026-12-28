#requires -Version 7.0
param(
    [switch]$SourceOnly,
    [switch]$Worktree,
    [switch]$EnforceBudget
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$script:PreCommitTimer = [System.Diagnostics.Stopwatch]::StartNew()
$script:Passed = 0
$script:Failed = 0
$script:Skipped = 0
$script:IndexTextCache = [System.Collections.Generic.Dictionary[string, string]]::new([System.StringComparer]::Ordinal)
$script:HeadTextCache = [System.Collections.Generic.Dictionary[string, string]]::new([System.StringComparer]::Ordinal)
$script:WorktreeTextCache = [System.Collections.Generic.Dictionary[string, string]]::new([System.StringComparer]::Ordinal)
# Keep hooks sub-second on normal local workloads and auto-report slowest checks if exceeded.
$script:MaxBatchedBlobBytes = 2 * 1024 * 1024
# Batch staged blob reads only when enough files are involved to beat per-file git show calls.
$script:PreloadBatchThreshold = 3
$script:PreloadError = $null
$script:InspectWorktree = $false
$script:UseWorktreeTextForStagedFiles = $false
$script:RustPanicPolicyLoaded = $false
$script:StagedFiles = [string[]]@()
$script:StagedChangedFileSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
$script:WorktreeChangedFileSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
$script:WorktreeUntrackedFileSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
$script:WorktreeHasStructuralChanges = $false
$script:WorktreeRustEntries = [System.Collections.Generic.Dictionary[string, object]]::new([StringComparer]::Ordinal)
$script:HookBudgetMs = 1000
$script:CheckTimings = [System.Collections.Generic.List[object]]::new()
$script:HookPolicyFiles = @(
    ".githooks/pre-commit",
    ".githooks/pre-push",
    "scripts/hooks/native-process.ps1",
    "scripts/hooks/internal-refactor.ps1",
    "scripts/hooks/rust-documentation.ps1",
    "scripts/check-rust-documentation.ps1",
    "scripts/check-internal-refactor.ps1",
    "scripts/hooks/pre-commit.ps1",
    "scripts/hooks/pre-commit-rust.ps1",
    "scripts/hooks/pre-push.ps1"
)
$script:SkillsIndexToolingFiles = @(
    "scripts/generate-skills-index.sh",
    ".llm/skills/manage-skills/scripts/generate_skills_index.py",
    ".llm/skills/manage-skills/scripts/validate_skills.py"
)
$script:HookPolicyChangedFiles = @()
$script:DocVersionSyncFiles = @("docs/library-usage.md", ".llm/context.md")
# Internal path classification for the changelog gate. Mirrors is_internal_path()
# in scripts/check-doc-consistency.sh EXACTLY (same patterns, same order); the
# lockstep is locked by tests/doc_consistency_policy_tests.rs. Update both lists
# together, then the fixture corpus at
# .github/test-fixtures/test-doc-consistency.sh.
$script:ChangelogInternalPathGlobs = [string[]]@(
    # Dot-directories
    ".github/*", ".githooks/*", ".devcontainer/*", ".config/*", ".vscode/*", ".claude/*",
    # Dev/build/agent directories
    "scripts/*", "tests/*", "test-fixtures/*", "formal/*", ".llm/*", "target/*", "progress/*", "tools/repo-checks/*",
    "clients/browser/src/*.test.ts", "clients/browser/scripts/test.mjs",
    "clients/browser/tests/*", "clients/native/tests/*", "clients/fortress/tests/*", "clients/fortress-wasm/tests/*",
    "benches/encoding/*",
    # Standalone compatibility fixture sources (both packages publish = false)
    "clients/fortress/src/*", "clients/fortress-wasm/src/*",
    "clients/fortress-wasm/harness.mjs", "clients/fortress-wasm/project/main.gd", "clients/fortress-wasm/README.md",
    # Standalone fixture lockfiles do not affect the release graph.
    "clients/native/Cargo.lock", "clients/fortress/Cargo.lock", "clients/fortress-wasm/Cargo.lock",
    "fuzz/Cargo.lock", "third_party/rtc-sctp/Cargo.lock", "third_party/rtc/Cargo.lock",
    "third_party/webrtc/Cargo.lock",
    # Test-only Rust sources
    "src/*_tests.rs", "src/*_test.rs", "src/*/tests.rs",
    "clients/native/src/*_tests.rs", "clients/native/src/*_test.rs", "clients/native/src/*/tests.rs",
    # Dedicated test-only sources in the vendored transport packages
    "third_party/rtc-sctp/src/*_tests.rs", "third_party/rtc-sctp/src/*_test.rs", "third_party/rtc-sctp/src/*/tests.rs",
    "third_party/rtc/src/*_tests.rs", "third_party/rtc/src/*_test.rs", "third_party/rtc/src/*/tests.rs",
    "third_party/webrtc/src/*_tests.rs", "third_party/webrtc/src/*_test.rs", "third_party/webrtc/src/*/tests.rs",
    # CI/infrastructure docs
    "docs/ci-cd-*", "docs/test-*", "docs/git-hooks-*", "docs/hooks-*", "docs/pre-commit-*",
    "docs/development.md", "docs/development/*", "docs/releasing.md", "docs/adr/msrv-consistency-enforcement.md",
    # Standalone internal files
    "Cargo.lock", "package.json", "package-lock.json", "PLAN.md", "AGENTS.md", "CLAUDE.md", "pre-push.txt", "pre-commit.txt", "logs_*.zip",
    # Linter and tool config
    ".markdownlint*", ".rumdl.toml", ".rumdl-version", ".lychee.toml", ".lycheecache", ".typos.toml", ".yamllint.yml",
    # VCS and Docker ignore files
    ".gitignore", ".dockerignore",
    # Build tool configs
    "clippy.toml", "deny.toml", "tarpaulin.toml", "rust-toolchain.toml", "mkdocs.yml", "requirements-docs.txt",
    "pyproject.toml", "uv.lock"
)
# [Unreleased] bullets must describe user-visible change only (issue #722).
# Case-insensitive .NET regexes; the prefix tolerates indentation and markup
# wrappers so `- **Tests:** ...` cannot slip through. Mirrored by
# CHANGELOG_FORBIDDEN_BULLET_RE in scripts/check-doc-consistency.sh and kept
# in lockstep by tests/doc_consistency_policy_tests.rs.
$script:ChangelogForbiddenBulletRes = [string[]]@(
    '^\s*-+\s*[*_"`]*\s*(tests?|ci)\s*:'
)
$script:WorktreePolicyPathspecs = @(
    "src",
    ".llm",
    "README.md",
    "scripts/generate-skills-index.sh",
    "Cargo.toml",
    # The changelog gate must see CHANGELOG.md changes so the -Worktree
    # preflight can verify that non-internal changes carry a changelog entry.
    "CHANGELOG.md"
    ".github/internal-refactor.json"
) + $script:DocVersionSyncFiles + $script:HookPolicyFiles
$script:PendingWorktreeStatus = $null
$script:PendingWorktreeUntracked = $null
$script:PendingRustPanicDiff = $null
$script:PendingChangelogBlob = $null
$script:PendingChangelogFiles = $null
$script:PendingChangelogRustDiff = $null
$script:WorktreeDiscoveryTimer = $null
$script:RustPanicGrepPattern = "((^|[^[:alnum:]_])(panic|todo|unimplemented|unreachable)[[:space:]]*(/\*[^*]*\*+([^/*][^*]*\*+)*/[[:space:]]*)*!)|(#\[[[:space:]]*(cfg[[:space:]]*\(|test|tokio::test|async_std::test|rstest))"

. (Join-Path $PSScriptRoot "native-process.ps1")
. (Join-Path $PSScriptRoot "internal-refactor.ps1")

# Worktree discovery is dominated by refreshing the Git index on repository
# filesystems. Start it before PowerShell registers the policy functions below,
# so that unavoidable I/O overlaps script setup instead of extending the hook's
# critical path. The results are consumed exactly once by
# Get-WorktreeChangedFiles; staged hooks retain their cheaper index-only query.
function Remove-PreCommitPendingGit {
    $pendingQueries = @(
        $script:PendingWorktreeStatus,
        $script:PendingWorktreeUntracked,
        $script:PendingRustPanicDiff,
        $script:PendingChangelogBlob,
        $script:PendingChangelogFiles,
        $script:PendingChangelogRustDiff
    )
    $script:PendingWorktreeStatus = $null
    $script:PendingWorktreeUntracked = $null
    $script:PendingRustPanicDiff = $null
    $script:PendingChangelogBlob = $null
    $script:PendingChangelogFiles = $null
    $script:PendingChangelogRustDiff = $null
    $firstError = $null
    foreach ($pending in $pendingQueries) {
        if ($null -ne $pending) {
            try { Remove-PendingGit -Pending $pending } catch {
                if ($null -eq $firstError) { $firstError = $_ }
            }
        }
    }
    if ($null -ne $firstError) { throw $firstError }
}

function Start-WorktreePolicyQueries {
    try {
        $script:WorktreeDiscoveryTimer = [System.Diagnostics.Stopwatch]::StartNew()
        # Start from the caller's directory while Git resolves the root.
        $rootedPathspecs = @($script:WorktreePolicyPathspecs | ForEach-Object { ":(top,literal)$_" })
        # These queries deliberately use pathspec magic, even in a literal-path session.
        # The tracked and untracked walks are independent filesystem scans;
        # starting them as sibling processes lets the two walks overlap instead
        # of serializing behind one full `status` refresh (issue #318: the
        # untracked scan was a measurable fraction of worktree discovery).
        $statusArguments = @(
            "--no-literal-pathspecs", "status", "--porcelain=v2", "-z", "--untracked-files=no", "--ignored=no", "--no-renames", "--"
        ) + $rootedPathspecs
        $script:PendingWorktreeStatus = Start-PendingGit -GitArguments $statusArguments
        $untrackedArguments = @(
            "--no-literal-pathspecs", "ls-files", "--full-name", "--others", "--exclude-standard", "-z", "--"
        ) + $rootedPathspecs
        $script:PendingWorktreeUntracked = Start-PendingGit -GitArguments $untrackedArguments
        $script:PendingChangelogRustDiff = Start-PendingGit -GitArguments @(
            "--no-literal-pathspecs", "diff", "--raw", "--no-abbrev", "--no-renames", "-z", "--no-relative", "HEAD", "--",
            ":(top,literal)src", ":(top,literal)CHANGELOG.md", ":(top,literal).github/internal-refactor.json"
        )
        # The content policy always reads the index, including on clean trees.
        # Overlap that read with discovery without changing its verdict.
        $script:PendingChangelogBlob = Start-PendingGit -GitArguments @("show", ":CHANGELOG.md")
    } catch {
        $startupError = $_
        try { Remove-PreCommitPendingGit } catch { }
        throw $startupError
    }
}

function Start-StagedPolicyQueries {
    try {
        $script:PendingChangelogFiles = Start-PendingGit -GitArguments @("diff", "--cached", "--name-only", "-z", "--diff-filter=ACMRTUXB")
        $script:PendingChangelogBlob = Start-PendingGit -GitArguments @("show", ":CHANGELOG.md")
        $script:PendingChangelogRustDiff = Start-PendingGit -GitArguments @("diff", "--raw", "--no-abbrev", "--no-renames", "-z", "--cached", "HEAD", "--", "*.rs")
    } catch {
        $startupError = $_
        try { Remove-PreCommitPendingGit } catch { }
        throw $startupError
    }
}

if (-not $SourceOnly) {
    $script:InspectWorktree = [bool]$Worktree
    try {
        if ($script:InspectWorktree) { Start-WorktreePolicyQueries }
        $script:RepoRoot = (Invoke-Git -Arguments @("rev-parse", "--show-toplevel")).Stdout.Trim()
        Set-Location $script:RepoRoot
        [Environment]::CurrentDirectory = $script:RepoRoot
        if (-not $script:InspectWorktree) { Start-StagedPolicyQueries }
    } catch {
        $startupError = $_
        try { Remove-PreCommitPendingGit } catch { }
        throw $startupError
    }
}

function Write-Step {
    param([string]$Message)
    Write-Host "[pre-commit] $Message"
}

function Write-Profile {
    param(
        [string]$Name,
        [long]$ElapsedMilliseconds
    )

    if ($env:SIGNAL_FISH_HOOK_PROFILE -eq "1") {
        Write-Host "[pre-commit] PROFILE: $Name ${ElapsedMilliseconds}ms"
    }
}

function Invoke-Check {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][scriptblock]$Check
    )

    $failedBefore = $script:Failed
    $timer = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        & $Check
    } catch {
        # Exceptions bypass Complete-PreCommit. Drain the content read when a
        # check throws before the changelog policy consumes it.
        $checkError = $_
        try { Remove-PreCommitPendingGit } catch { }
        throw $checkError
    } finally {
        $timer.Stop()
        [void]$script:CheckTimings.Add([pscustomobject]@{
                Name = $Name
                ElapsedMilliseconds = [long]$timer.ElapsedMilliseconds
            })
        Write-Profile -Name $Name -ElapsedMilliseconds $timer.ElapsedMilliseconds
    }

    return $script:Failed -eq $failedBefore
}

function Pass {
    param([string]$Name)
    Write-Host "PASS: $Name"
    $script:Passed++
}

function Fail {
    param(
        [string]$Name,
        [string]$Message
    )
    Write-Host "FAIL: $Name"
    Write-Host "[pre-commit] ERROR: $Message"
    $script:Failed++
}

function Skip {
    param(
        [string]$Name,
        [string]$Reason
    )
    Write-Host "SKIP: $Name ($Reason)"
    $script:Skipped++
}

function Get-StagedFiles {
    param([string[]]$Pathspecs = @())

    # --diff-filter=ACDMR already includes C (Copied): the letters are
    # A(dded) C(opied) D(eleted) M(odified) R(enamed). It is not "missing" C.
    # We also do not pass -C/--find-copies (omitted for speed), so git never
    # emits C anyway — a copied file surfaces as A — making any extra "C" a no-op.
    $arguments = @("diff", "--cached", "--name-only", "-z", "--diff-filter=ACDMR", "--") + $Pathspecs
    $result = Invoke-Git -Arguments $arguments
    if ([string]::IsNullOrEmpty($result.Stdout)) {
        return @()
    }

    $result.Stdout.Split([char]0, [System.StringSplitOptions]::RemoveEmptyEntries)
}

function Add-UniqueGitPaths {
    param(
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$NulDelimitedPaths,
        [Parameter(Mandatory = $true)][AllowEmptyCollection()][System.Collections.Generic.List[string]]$OrderedPaths,
        [Parameter(Mandatory = $true)][AllowEmptyCollection()][System.Collections.Generic.HashSet[string]]$SeenPaths,
        [AllowNull()][System.Collections.Generic.HashSet[string]]$ChangedSet = $null
    )

    if ([string]::IsNullOrEmpty($NulDelimitedPaths)) {
        return
    }

    foreach ($path in $NulDelimitedPaths.Split([char]0, [System.StringSplitOptions]::RemoveEmptyEntries)) {
        if ($null -ne $ChangedSet) {
            [void]$ChangedSet.Add($path)
        }
        if ($SeenPaths.Add($path)) {
            [void]$OrderedPaths.Add($path)
        }
    }
}

function Get-WorktreeChangedFiles {
    param([string[]]$Pathspecs = @())

    $orderedPaths = [System.Collections.Generic.List[string]]::new()
    $seenPaths = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    $script:StagedChangedFileSet.Clear()
    $script:WorktreeChangedFileSet.Clear()
    $script:WorktreeUntrackedFileSet.Clear()
    $script:WorktreeRustEntries.Clear()
    $script:WorktreeHasStructuralChanges = $false

    # Two concurrent queries replace one full status walk: the tracked
    # porcelain query skips the untracked scan entirely
    # (--untracked-files=no) and the untracked walk runs as a sibling
    # `ls-files --others` process, so the two independent filesystem scans
    # overlap instead of serializing behind one status refresh. Classification
    # parity: `ls-files --others --exclude-standard` reports exactly the files
    # porcelain lists under "?" (ignored files stay excluded in both), and
    # they land in the same worktree and untracked sets below. The pre-push
    # hook already relies on this parity for its worktree preflight.
    # Policy checks only need the current paths, so skip rename similarity
    # detection. Git will report those changes as delete/add records instead.
    $statusArguments = @("status", "--porcelain=v2", "-z", "--untracked-files=no", "--ignored=no", "--no-renames", "--") + $Pathspecs
    $untrackedArguments = @("ls-files", "--full-name", "--others", "--exclude-standard", "-z", "--") + $Pathspecs
    $statusResult = $null
    $statusError = $null
    try {
        $statusResult = if ($null -eq $script:PendingWorktreeStatus) {
            Invoke-Git -Arguments $statusArguments
        } else {
            Wait-PendingGit -Pending $script:PendingWorktreeStatus -GitArguments $statusArguments
        }
    } catch {
        # Remember the failure and still drain the sibling walk below, so a
        # failed tracked query cannot orphan the untracked process.
        $statusError = $_
    }
    $script:PendingWorktreeStatus = $null
    $untrackedResult = if ($null -eq $script:PendingWorktreeUntracked) {
        Invoke-Git -Arguments $untrackedArguments
    } else {
        Wait-PendingGit -Pending $script:PendingWorktreeUntracked -GitArguments $untrackedArguments
    }
    $script:PendingWorktreeUntracked = $null
    if ($null -ne $statusError) {
        throw $statusError
    }
    $records = $statusResult.Stdout.Split([char]0, [System.StringSplitOptions]::RemoveEmptyEntries)
    $skipRenameSource = $false
    foreach ($record in $records) {
        if ($skipRenameSource) {
            $skipRenameSource = $false
            continue
        }
        $recordType = $record.Substring(0, 1)
        if ($recordType -ceq '#') { continue }
        $fieldCount = switch ($recordType) {
            '1' { 9 }
            '2' { 10 }
            'u' { 11 }
            '?' { throw "Unexpected untracked record from tracked git status query: $record" }
            default { throw "Unable to parse git status porcelain record: $record" }
        }
        $fields = $record.Split([char]' ', $fieldCount)
        if ($fields.Length -ne $fieldCount -or $fields[1].Length -ne 2 -or $fields[-1].Length -eq 0) {
            throw "Unable to parse git status porcelain record: $record"
        }
        $indexStatus = [string]$fields[1][0]
        $worktreeStatus = [string]$fields[1][1]
        $path = $fields[-1]
        if ($recordType -ceq '1' -and $fields[2] -ceq 'N...' -and $path.EndsWith('.rs', [StringComparison]::Ordinal)) {
            # Porcelain v2 carries the HEAD object and the actual worktree mode.
            # Match old blobs against this discovery result before reuse.
            $script:WorktreeRustEntries[$path] = @{
                Old = $fields[6]
                New = $null
                Reject = $fields[3] -cne $fields[5] -or $fields[3] -cnotin @('100644', '100755')
            }
        }
        if ($seenPaths.Add($path)) {
            [void]$orderedPaths.Add($path)
        }

        if ($indexStatus -ne ".") {
            [void]$script:StagedChangedFileSet.Add($path)
        }
        if ($worktreeStatus -ne ".") {
            [void]$script:WorktreeChangedFileSet.Add($path)
        }

        if ($indexStatus -cnotin @(".", "M") -or $worktreeStatus -cnotin @(".", "M")) {
            $script:WorktreeHasStructuralChanges = $true
        }
        $skipRenameSource = $recordType -ceq '2'
    }

    foreach ($path in $untrackedResult.Stdout.Split([char]0, [System.StringSplitOptions]::RemoveEmptyEntries)) {
        if ($seenPaths.Add($path)) {
            [void]$orderedPaths.Add($path)
        }
        [void]$script:WorktreeChangedFileSet.Add($path)
        [void]$script:WorktreeUntrackedFileSet.Add($path)
    }

    foreach ($path in $orderedPaths) {
        $path
    }
}

function Test-StagedAny {
    param([string[]]$Pathspecs)
    @(Get-StagedFiles -Pathspecs $Pathspecs).Count -gt 0
}

function Get-IndexText {
    param([Parameter(Mandatory = $true)][string]$Path)

    if ($script:IndexTextCache.ContainsKey($Path)) {
        return $script:IndexTextCache[$Path]
    }

    $result = Invoke-Native -FileName "git" -Arguments @("show", ":$Path")
    if ($result.ExitCode -ne 0) {
        return $null
    }
    $script:IndexTextCache[$Path] = $result.Stdout
    $result.Stdout
}

function Get-StagedOrWorkingTreeText {
    param([Parameter(Mandatory = $true)][string]$Path)

    $text = Get-IndexText -Path $Path
    if ($null -ne $text) {
        return $text
    }

    $absolutePath = [IO.Path]::GetFullPath($Path, $script:RepoRoot)
    if (Test-Path -LiteralPath $absolutePath) {
        return [System.IO.File]::ReadAllText($absolutePath)
    }

    $null
}

function Get-WorktreeText {
    param([Parameter(Mandatory = $true)][string]$Path)

    if ($script:WorktreeTextCache.ContainsKey($Path)) {
        return $script:WorktreeTextCache[$Path]
    }

    $absolutePath = [IO.Path]::GetFullPath($Path, $script:RepoRoot)
    if (-not (Test-Path -LiteralPath $absolutePath)) {
        return $null
    }

    $text = [System.IO.File]::ReadAllText($absolutePath)
    $script:WorktreeTextCache[$Path] = $text
    $text
}

function Get-PolicyText {
    param([Parameter(Mandatory = $true)][string]$Path)

    if ($script:InspectWorktree) {
        return Get-WorktreeText -Path $Path
    }

    Get-IndexText -Path $Path
}

function Get-IndexFiles {
    param([string[]]$Pathspecs)

    $arguments = @("--literal-pathspecs", "ls-files", "-z", "--") + $Pathspecs
    $result = Invoke-Git -Arguments $arguments
    if ([string]::IsNullOrEmpty($result.Stdout)) {
        return @()
    }
    $result.Stdout.Split([char]0, [System.StringSplitOptions]::RemoveEmptyEntries)
}

function Get-GitPathFileName {
    param([Parameter(Mandatory = $true)][string]$Path)

    $lastSlash = $Path.LastIndexOf("/")
    if ($lastSlash -lt 0) {
        return $Path
    }

    $Path.Substring($lastSlash + 1)
}

function Get-IndexObjectId {
    param([Parameter(Mandatory = $true)][string]$Path)

    $result = Invoke-Git -Arguments @("ls-files", "-s", "--", $Path)
    foreach ($rawLine in $result.Stdout -split "`n") {
        $line = $rawLine.TrimEnd("`r")
        if ([string]::IsNullOrWhiteSpace($line)) {
            continue
        }

        $tabIndex = $line.IndexOf("`t")
        if ($tabIndex -lt 0) {
            continue
        }

        $metadata = $line.Substring(0, $tabIndex)
        $fields = @($metadata.Split(" ", [System.StringSplitOptions]::RemoveEmptyEntries))
        if ($fields.Count -ge 2) {
            return $fields[1]
        }
    }

    $null
}

function Get-IndexSkillFileObjectIds {
    $result = Invoke-Git -Arguments @("ls-files", "-s", "-z", "--", ":(glob).llm/skills/*/SKILL.md")
    $objectIdsByPath = [System.Collections.Generic.Dictionary[string, string]]::new([System.StringComparer]::Ordinal)
    if ([string]::IsNullOrEmpty($result.Stdout)) {
        return $objectIdsByPath
    }

    foreach ($record in $result.Stdout.Split([char]0, [System.StringSplitOptions]::RemoveEmptyEntries)) {
        $tabIndex = $record.IndexOf("`t")
        if ($tabIndex -lt 0) {
            throw "Unable to parse git ls-files record: $record"
        }

        $metadata = $record.Substring(0, $tabIndex)
        $path = $record.Substring($tabIndex + 1)
        if ((Get-GitPathFileName -Path $path) -eq "index.md") {
            continue
        }

        $fields = @($metadata.Split(" ", [System.StringSplitOptions]::RemoveEmptyEntries))
        if ($fields.Count -lt 2) {
            throw "Unable to parse git ls-files metadata: $metadata"
        }

        $objectIdsByPath[$path] = $fields[1]
    }

    return $objectIdsByPath
}

function Get-IndexFileObjectIds {
    param([Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$Pathspecs)

    $objectIdsByPath = [System.Collections.Generic.Dictionary[string, string]]::new([System.StringComparer]::Ordinal)
    if ($Pathspecs.Count -eq 0) {
        return $objectIdsByPath
    }

    $arguments = @("--literal-pathspecs", "ls-files", "-s", "-z", "--") + $Pathspecs
    $result = Invoke-Git -Arguments $arguments
    if ([string]::IsNullOrEmpty($result.Stdout)) {
        return $objectIdsByPath
    }

    foreach ($record in $result.Stdout.Split([char]0, [System.StringSplitOptions]::RemoveEmptyEntries)) {
        $tabIndex = $record.IndexOf("`t")
        if ($tabIndex -lt 0) {
            throw "Unable to parse git ls-files record: $record"
        }

        $metadata = $record.Substring(0, $tabIndex)
        $path = $record.Substring($tabIndex + 1)
        $fields = @($metadata.Split(" ", [System.StringSplitOptions]::RemoveEmptyEntries))
        if ($fields.Count -lt 2) {
            throw "Unable to parse git ls-files metadata: $metadata"
        }

        $objectIdsByPath[$path] = $fields[1]
    }

    return $objectIdsByPath
}

function Read-AsciiLineFromBytes {
    param(
        [Parameter(Mandatory = $true)][byte[]]$Bytes,
        [Parameter(Mandatory = $true)][ref]$Offset
    )

    if ($Offset.Value -ge $Bytes.Length) {
        return $null
    }

    $start = $Offset.Value
    while ($Offset.Value -lt $Bytes.Length -and $Bytes[$Offset.Value] -ne 10) {
        $Offset.Value++
    }

    $length = $Offset.Value - $start
    $line = [System.Text.Encoding]::ASCII.GetString($Bytes, $start, $length).TrimEnd("`r")
    if ($Offset.Value -lt $Bytes.Length -and $Bytes[$Offset.Value] -eq 10) {
        $Offset.Value++
    }

    $line
}

function Get-BoundedIndexBlobTexts {
    param([string[]]$ObjectIds, [switch]$AllowBudgetMiss)

    $startInfo = New-NativeProcessStartInfo -FileName 'git' -Arguments @('cat-file', '--batch') -RedirectStandardInput
    foreach ($objectId in $ObjectIds) {
        if ($objectId -cnotmatch '^(?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64})$') { throw 'Invalid Git object id in blob batch' }
    }

    $process = [Diagnostics.Process]::Start($startInfo)
    $stdin = $null
    $stdout = $null
    $stderr = $null
    $stderrTask = $null
    $write = $null
    try {
        $stdin = $process.StandardInput
        $stdout = [IO.BinaryReader]::new([IO.BufferedStream]::new($process.StandardOutput.BaseStream))
        $stderr = $process.StandardError
        $stderrTask = $stderr.ReadToEndAsync()
        $texts = [System.Collections.Generic.Dictionary[string, string]]::new([StringComparer]::OrdinalIgnoreCase)
        # SHA-256 ID, type, signed 64-bit size, and separators fit in 96 bytes.
        $headerBytes = [byte[]]::new(96)
        $utf8 = [Text.UTF8Encoding]::new($false)
        $totalBytes = [long]0
        $stdin.AutoFlush = $true
        # Drain output while Git reads requests so neither pipe can block the other.
        $write = $stdin.WriteAsync(($ObjectIds -join "`n") + "`n")
        foreach ($objectId in $ObjectIds) {
            $length = 0
            while (($value = $stdout.ReadByte()) -ne 10) {
                if ($value -lt 0 -or $length -eq $headerBytes.Length) { throw 'Unexpected git cat-file --batch size header' }
                $headerBytes[$length++] = [byte]$value
            }
            $header = [Text.Encoding]::ASCII.GetString($headerBytes, 0, $length)
            $fields = $header.Split(' ', [StringSplitOptions]::RemoveEmptyEntries)
            if ($fields.Count -ne 3 -or $fields[1] -cne 'blob' -or -not [StringComparer]::OrdinalIgnoreCase.Equals($fields[0], $objectId)) {
                throw "Unexpected git cat-file --batch size header: $header"
            }
            $size = [long]::Parse($fields[2], [Globalization.CultureInfo]::InvariantCulture)
            if ($size -lt 0 -or $size -gt $script:MaxBatchedBlobBytes - $totalBytes) {
                if ($AllowBudgetMiss) { return $null }
                throw "Staged blob batch is above the $script:MaxBatchedBlobBytes byte pre-commit limit."
            }
            # Check Git's size header before allocating or retaining the body.
            $bytes = $stdout.ReadBytes([int]$size)
            if ($bytes.Length -ne $size) { throw "git cat-file --batch returned truncated content for $objectId" }
            if ($stdout.ReadByte() -ne 10) { throw "git cat-file --batch returned no terminator for $objectId" }
            $texts[$objectId] = $utf8.GetString($bytes)
            $totalBytes += $size
        }
        [void]$write.GetAwaiter().GetResult()
        $stdin.Close()
        $process.WaitForExit()
        if ($process.ExitCode -ne 0) { throw "git cat-file --batch failed: $($stderrTask.GetAwaiter().GetResult())" }
        $texts
    } finally {
        try {
            # A Git launcher can leave a child writing the refused body.
            if (-not $process.HasExited) {
                try { $process.Kill($true) } catch { if (-not $process.HasExited) { throw } }
            }
            if ($null -ne $stdout) {
                $stdout.Dispose()
                $stdout = $null
            }
            if ($null -ne $write) {
                try { [void]$write.GetAwaiter().GetResult() } catch { }
            }
            $process.WaitForExit()
            if ($null -ne $stderrTask) { [void]$stderrTask.GetAwaiter().GetResult() }
        } finally {
            # Close the input pipe without flushing a failed write again.
            if ($null -ne $stdin) { $stdin.BaseStream.Dispose() }
            if ($null -ne $stdout) { $stdout.Dispose() }
            if ($null -ne $stderr) { $stderr.Dispose() }
            $process.Dispose()
        }
    }
}

function Get-IndexBlobTexts {
    param(
        [Parameter(Mandatory = $true)][string[]]$ObjectIds,
        [switch]$AllowBudgetMiss,
        [switch]$SingleProcess
    )

    $textsByObjectId = [System.Collections.Generic.Dictionary[string, string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    $orderedObjectIds = [System.Collections.Generic.List[string]]::new()
    $seenObjectIds = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($objectId in $ObjectIds) {
        if ($seenObjectIds.Add($objectId)) {
            [void]$orderedObjectIds.Add($objectId)
        }
    }

    if ($orderedObjectIds.Count -eq 0) {
        return $textsByObjectId
    }

    if ($SingleProcess) {
        return Get-BoundedIndexBlobTexts -ObjectIds $orderedObjectIds.ToArray() -AllowBudgetMiss:$AllowBudgetMiss
    } else {
        $batchInput = ($orderedObjectIds -join "`n") + "`n"
        $sizeCheck = Invoke-NativeWithInput -FileName "git" -Arguments @("cat-file", "--batch-check=%(objectname) %(objecttype) %(objectsize)") -InputText $batchInput
        if ($sizeCheck.ExitCode -ne 0) {
            throw "git cat-file --batch-check failed:`n$($sizeCheck.Output)"
        }

        $totalByteCount = [int64]0
        foreach ($rawLine in $sizeCheck.Stdout -split "`n") {
            $line = $rawLine.Trim()
            if ([string]::IsNullOrWhiteSpace($line)) {
                continue
            }

            $fields = @($line.Split(" ", [System.StringSplitOptions]::RemoveEmptyEntries))
            if ($fields.Count -ne 3 -or $fields[1] -ne "blob") {
                throw "Unexpected git cat-file --batch-check line: $line"
            }

            $totalByteCount += [int64]::Parse($fields[2], [System.Globalization.CultureInfo]::InvariantCulture)
            if ($totalByteCount -gt $script:MaxBatchedBlobBytes) {
                if ($AllowBudgetMiss) { return $null }
                throw "Staged blob batch is $totalByteCount bytes, above the $script:MaxBatchedBlobBytes byte pre-commit limit. Split oversized .llm files and run ./scripts/generate-skills-index.sh."
            }
        }

        $result = Invoke-NativeBytesWithInput -FileName "git" -Arguments @("cat-file", "--batch") -InputText $batchInput
        if ($result.ExitCode -ne 0) {
            throw "git cat-file --batch failed:`n$($result.Output)"
        }

    }

    $offset = 0
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    foreach ($requestedObjectId in $orderedObjectIds) {
        $header = Read-AsciiLineFromBytes -Bytes $result.StdoutBytes -Offset ([ref]$offset)
        if ($null -eq $header) {
            throw "git cat-file --batch ended before object $requestedObjectId"
        }

        $headerFields = @($header.Split(" ", [System.StringSplitOptions]::RemoveEmptyEntries))
        if ($headerFields.Count -ne 3 -or $headerFields[1] -ne "blob") {
            throw "Unexpected git cat-file header for ${requestedObjectId}: $header"
        }

        $objectId = $headerFields[0]
        if (-not [System.StringComparer]::OrdinalIgnoreCase.Equals($objectId, $requestedObjectId)) {
            throw "git cat-file --batch returned $objectId while reading $requestedObjectId"
        }

        $byteCount = [int64]::Parse($headerFields[2], [System.Globalization.CultureInfo]::InvariantCulture)
        if ($byteCount -gt [int]::MaxValue) {
            throw "Skill file blob is too large to read in pre-commit: $objectId"
        }
        if ($offset + $byteCount -gt $result.StdoutBytes.Length) {
            throw "git cat-file --batch returned truncated content for $objectId"
        }

        $content = $utf8NoBom.GetString($result.StdoutBytes, $offset, [int]$byteCount)
        $textsByObjectId[$objectId] = $content
        $offset += [int]$byteCount
        if ($offset -lt $result.StdoutBytes.Length -and $result.StdoutBytes[$offset] -eq 10) {
            $offset++
        }
    }

    return $textsByObjectId
}

function Add-IndexTextCache {
    param([AllowEmptyCollection()][string[]]$Pathspecs, [switch]$AllowBudgetMiss)

    if ($Pathspecs.Count -eq 0) {
        return
    }

    $objectIdsByPath = Get-IndexFileObjectIds -Pathspecs $Pathspecs
    if ($objectIdsByPath.Count -eq 0) {
        return
    }

    $paths = [string[]]@($objectIdsByPath.Keys)
    $blobTextsByObjectId = Get-IndexBlobTexts -ObjectIds ([string[]]@($paths | ForEach-Object { $objectIdsByPath[$_] })) -AllowBudgetMiss:$AllowBudgetMiss
    if ($null -eq $blobTextsByObjectId) {
        return
    }
    foreach ($path in $paths) {
        $objectId = $objectIdsByPath[$path]
        if ($blobTextsByObjectId.ContainsKey($objectId)) {
            $script:IndexTextCache[$path] = $blobTextsByObjectId[$objectId]
        }
    }
}

function Get-LineCount {
    param([AllowNull()][string]$Text)

    if ([string]::IsNullOrEmpty($Text)) {
        return 0
    }

    $normalized = $Text -replace "`r`n", "`n" -replace "`r", "`n"
    $count = $normalized.Split("`n").Count
    if ($normalized.EndsWith("`n")) {
        $count--
    }
    $count
}

function Set-IndexText {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )

    $tempPath = [System.IO.Path]::GetTempFileName()
    try {
        [System.IO.File]::WriteAllText(
            $tempPath,
            $Content,
            [System.Text.UTF8Encoding]::new($false)
        )
        $hash = (Invoke-Git -Arguments @("hash-object", "-w", "--", $tempPath)).Stdout.Trim()
        [void](Invoke-Git -Arguments @("update-index", "--add", "--cacheinfo", "100644", $hash, $Path))
        $script:IndexTextCache[$Path] = $Content
        $hash
    } finally {
        Remove-Item -LiteralPath $tempPath -Force -ErrorAction SilentlyContinue
    }
}

function ConvertTo-LfText {
    param([AllowNull()][string]$Text)

    if ($null -eq $Text) {
        return $null
    }

    $Text -replace "`r`n", "`n" -replace "`r", "`n"
}

function Test-WorktreeTextMatchesIndexText {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$IndexContent
    )

    $worktreeText = Get-WorktreeText -Path $Path
    if ($null -eq $worktreeText) {
        return $false
    }

    (ConvertTo-LfText -Text $worktreeText) -eq (ConvertTo-LfText -Text $IndexContent)
}

function Set-WorktreeText {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$Content
    )

    $absolutePath = [IO.Path]::GetFullPath($Path, $script:RepoRoot)
    [System.IO.File]::WriteAllText($absolutePath, $Content, [System.Text.UTF8Encoding]::new($false))
    $script:WorktreeTextCache[$Path] = $Content
}

function Test-FastHookSource {
    if ($null -ne $script:PreloadError) {
        Skip "Hook speed policy" "staged content preload failed"
        return
    }

    $stagedHookFiles = [string[]]@(if ($script:HookPolicyChangedFiles.Count -gt 0) {
        $script:HookPolicyChangedFiles
    } else {
        $script:StagedFiles | Where-Object { $script:HookPolicyFiles -contains $_ }
    })
    if ($stagedHookFiles.Count -eq 0) {
        Skip "Hook speed policy" "no hook files staged"
        return
    }

    $slowCommandPattern = "^\s*(&\s*)?[""']?cargo[""']?\s+(fmt|clippy|test|doc|check|build|install)\b|^\s*(&\s*)?[""']?npm[""']?\s+(install|ci)\b|^\s*(&\s*)?[""']?npx[""']?\b|Invoke-Native\s+-FileName\s+[""'](cargo|npm|npx)[""']|Start-Process\s+[""']?(cargo|npm|npx)[""']?"
    $violations = [System.Collections.Generic.List[string]]::new()
    $useWorktreeText = $script:InspectWorktree -or $script:UseWorktreeTextForStagedFiles

    foreach ($file in $stagedHookFiles) {
        $content = if ($useWorktreeText) {
            Get-WorktreeText -Path $file
        } else {
            Get-PolicyText -Path $file
        }
        if ($null -eq $content) {
            continue
        }

        $lineNumber = 0
        foreach ($line in $content -split "`r?`n") {
            $lineNumber++
            $trimmed = $line.TrimStart()
            if ($trimmed.StartsWith("#")) {
                continue
            }
            if ($trimmed.IndexOf("cargo", [System.StringComparison]::OrdinalIgnoreCase) -lt 0 -and
                $trimmed.IndexOf("npm", [System.StringComparison]::OrdinalIgnoreCase) -lt 0 -and
                $trimmed.IndexOf("npx", [System.StringComparison]::OrdinalIgnoreCase) -lt 0) {
                continue
            }
            if ($trimmed -match $slowCommandPattern) {
                [void]$violations.Add("${file}:${lineNumber}: $trimmed")
            }
        }
    }

    if ($violations.Count -gt 0) {
        Fail "Hook speed policy" "Git hooks must not run slow semantic or install commands.`n$($violations -join "`n")"
    } else {
        Pass "Hook speed policy"
    }
}

function Add-StagedContentPreload {
    $skillsIndexTriggered = @($script:StagedFiles | Where-Object {
            $script:SkillsIndexToolingFiles -contains $_ -or
            ($_.StartsWith(".llm/skills/") -and $_.EndsWith(".md"))
        }).Count -gt 0
    $preloadPaths = @($script:StagedFiles | Where-Object {
            ($script:HookPolicyFiles -contains $_) -or
            ($_.StartsWith(".llm/") -and $_.EndsWith(".md") -and
                -not ($skillsIndexTriggered -and $_.StartsWith(".llm/skills/"))) -or
            $_ -eq "README.md"
        })

    $preloadTimer = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        if ($preloadPaths.Count -gt $script:PreloadBatchThreshold) {
            Add-IndexTextCache -Pathspecs $preloadPaths
        }
    } catch {
        $script:PreloadError = $_.Exception.Message
    } finally {
        $preloadTimer.Stop()
        [void]$script:CheckTimings.Add([pscustomobject]@{
                Name = "Staged content preload"
                ElapsedMilliseconds = [long]$preloadTimer.ElapsedMilliseconds
            })
        Write-Profile -Name "Staged content preload" -ElapsedMilliseconds $preloadTimer.ElapsedMilliseconds
    }
}

function Test-ProductionRustSourcePath {
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not ($Path.StartsWith("src/") -and $Path.EndsWith(".rs"))) {
        return $false
    }

    $fileName = Get-GitPathFileName -Path $Path
    if ($fileName -in @("test.rs", "tests.rs") -or $fileName.EndsWith("_test.rs") -or $fileName.EndsWith("_tests.rs")) {
        return $false
    }

    -not ($Path.Contains("/test/") -or $Path.Contains("/tests/"))
}

function Get-RustPanicDiffArguments {
    param([string[]]$Pathspecs)

    $diffBase = if ($script:InspectWorktree) { "HEAD" } else { "--cached" }
    @("--literal-pathspecs", "diff", $diffBase, "--unified=0", "--no-color", "-G", $script:RustPanicGrepPattern, "--") + $Pathspecs
}

function Test-RustPanicPolicyRelevantDiff {
    param([Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$Pathspecs)

    if ($Pathspecs.Count -eq 0) {
        return $false
    }

    $arguments = Get-RustPanicDiffArguments -Pathspecs $Pathspecs
    $pending = $script:PendingRustPanicDiff
    $script:PendingRustPanicDiff = $null
    $result = if ($null -eq $pending) {
        Invoke-Native -FileName "git" -Arguments $arguments
    } else {
        Wait-PendingGit -Pending $pending -GitArguments $arguments -AllowFailure
    }
    if ($script:InspectWorktree) {
        # Git cannot see untracked files. A file without any of these names
        # cannot introduce a panic macro. Let the full scanner handle all
        # other untracked files and keep its fallback if the diff failed.
        foreach ($path in $Pathspecs) {
            if (-not $script:WorktreeUntrackedFileSet.Contains($path)) {
                continue
            }
            if ($result.ExitCode -ne 0) {
                return $true
            }
            $content = Get-WorktreeText -Path $path
            if ($null -eq $content -or $content -cmatch 'panic|todo|unimplemented|unreachable') {
                return $true
            }
        }
    }
    if ($result.ExitCode -ne 0 -and $script:InspectWorktree -and $result.Output -match "unknown revision|bad revision|ambiguous argument 'HEAD'|Not a valid object name HEAD") {
        return $true
    }
    if ($result.ExitCode -ne 0) {
        throw "git diff Rust panic policy precheck failed:`n$($result.Output)"
    }

    # The full, line-aware Rust scanner is needed only when a panic macro is
    # added or a test-context guard is removed. A new #[test]/#[cfg(test)] can
    # only narrow production exposure, while removed panic macros cannot create
    # a new production panic. Parsing zero-context matching hunks avoids loading
    # the large scanner for those safe, common test-only additions.
    $panicLinePattern = '(^|[^A-Za-z0-9_])(panic|todo|unimplemented|unreachable)\s*(/\*.*\*/\s*)*!'
    $testContextLinePattern = '#\[\s*(cfg\s*\(|test|tokio::test|async_std::test|rstest)'
    foreach ($rawLine in $result.Stdout -split "`n") {
        $line = $rawLine.TrimEnd("`r")
        if ($line.StartsWith("+++") -or $line.StartsWith("---")) {
            continue
        }
        if ($line.StartsWith("+") -and $line.Substring(1) -match $panicLinePattern) {
            return $true
        }
        if ($line.StartsWith("-") -and $line.Substring(1) -match $testContextLinePattern) {
            return $true
        }
    }

    return $false
}

function Test-WorktreeIndexPolicyConsistency {
    if (-not $script:InspectWorktree) {
        return
    }

    $conflicts = [System.Collections.Generic.List[string]]::new()
    foreach ($path in $script:StagedChangedFileSet) {
        # The changelog gate consumes CHANGELOG.md as a changed-path presence
        # signal, never as content, so index/worktree disagreement on it
        # cannot invalidate a -Worktree verdict.
        if ($path -ceq "CHANGELOG.md") {
            continue
        }
        if ($script:WorktreeChangedFileSet.Contains($path)) {
            [void]$conflicts.Add($path)
        }
    }

    if ($conflicts.Count -eq 0) {
        Skip "Worktree/index policy consistency" "no staged policy paths with unstaged edits"
        return
    }

    $conflictList = ([string[]]@($conflicts | Sort-Object)) -join "`n"
    Fail "Worktree/index policy consistency" "These policy paths have staged content that differs from the worktree. The real git hook validates the staged snapshot, so -Worktree cannot prove the commit is safe until the index and worktree agree.`n$conflictList"
}


function Get-SkillMetadataFromText {
    param([AllowNull()][string]$Content)

    if ([string]::IsNullOrEmpty($Content)) {
        return $null
    }

    $name = ""
    $title = ""
    $descriptionLines = [System.Collections.Generic.List[string]]::new()
    $readingDescription = $false
    $frontmatterClosed = $false
    foreach ($line in $Content -split "`r?`n") {
        if (-not $frontmatterClosed) {
            if ($line.StartsWith("name:")) {
                $name = $line.Substring("name:".Length).Trim()
                continue
            }
            if ($line.StartsWith("description:")) {
                $inlineDescription = $line.Substring("description:".Length).Trim()
                if ($inlineDescription -notin @(">", ">-", "|", "|-")) {
                    [void]$descriptionLines.Add($inlineDescription.Trim('"', "'"))
                }
                $readingDescription = $true
                continue
            }
            if ($line -eq "---" -and -not [string]::IsNullOrWhiteSpace($name)) {
                $frontmatterClosed = $true
                $readingDescription = $false
                continue
            }
            if ($readingDescription -and $line.StartsWith("  ")) {
                [void]$descriptionLines.Add($line.Trim())
            }
            continue
        }

        if ($line.StartsWith("# ")) {
            $title = $line.Substring(2).Trim()
            break
        }
    }

    $description = ([string[]]@($descriptionLines)) -join " "
    if ([string]::IsNullOrWhiteSpace($name) -or [string]::IsNullOrWhiteSpace($description) -or [string]::IsNullOrWhiteSpace($title)) {
        return $null
    }

    [pscustomobject]@{ Name = $name; Description = $description; Title = $title }
}

function New-SkillsIndexContent {
    $lines = [System.Collections.Generic.List[string]]::new()
    [void]$lines.Add("# Skills Index")
    [void]$lines.Add("")
    [void]$lines.Add("> WARNING: Auto-generated by")
    [void]$lines.Add("> ``.llm/skills/manage-skills/scripts/generate_skills_index.py``. Do not edit manually.")
    [void]$lines.Add("")
    [void]$lines.Add("Agents should select a skill from its description, then load only that ``SKILL.md`` and the")
    [void]$lines.Add("resources it directs them to read or run.")
    [void]$lines.Add("")
    [void]$lines.Add("## Available Skills")
    [void]$lines.Add("")
    [void]$lines.Add("<!-- markdown" + "lint-disable MD013 -->")
    [void]$lines.Add("")

    $objectIdsByPath = Get-IndexSkillFileObjectIds
    $paths = [string[]]@($objectIdsByPath.Keys)
    [array]::Sort($paths, [System.StringComparer]::Ordinal)
    $blobTextsByObjectId = Get-IndexBlobTexts -ObjectIds ([string[]]@($paths | ForEach-Object { $objectIdsByPath[$_] }))

    foreach ($path in $paths) {
        $objectId = $objectIdsByPath[$path]
        if (-not $blobTextsByObjectId.ContainsKey($objectId)) {
            continue
        }
        $content = $blobTextsByObjectId[$objectId]
        $script:IndexTextCache[$path] = $content
        $metadata = Get-SkillMetadataFromText -Content $content
        if ($null -ne $metadata) {
            $relativePath = $path.Substring(".llm/skills/".Length)
            [void]$lines.Add("- [$($metadata.Title)]($relativePath) (``$($metadata.Name)``) — $($metadata.Description)")
        }
    }

    [void]$lines.Add("")
    [void]$lines.Add("<!-- markdown" + "lint-enable MD013 -->")

    ($lines -join "`n") + "`n"
}

function ConvertTo-GitRelativePath {
    param([Parameter(Mandatory = $true)][string]$Path)

    $relative = [System.IO.Path]::GetRelativePath($script:RepoRoot, $Path)
    $relative.Replace([System.IO.Path]::DirectorySeparatorChar, "/").Replace([System.IO.Path]::AltDirectorySeparatorChar, "/")
}

function New-WorktreeSkillsIndexContent {
    $lines = [System.Collections.Generic.List[string]]::new()
    [void]$lines.Add("# Skills Index")
    [void]$lines.Add("")
    [void]$lines.Add("> WARNING: Auto-generated by")
    [void]$lines.Add("> ``.llm/skills/manage-skills/scripts/generate_skills_index.py``. Do not edit manually.")
    [void]$lines.Add("")
    [void]$lines.Add("Agents should select a skill from its description, then load only that ``SKILL.md`` and the")
    [void]$lines.Add("resources it directs them to read or run.")
    [void]$lines.Add("")
    [void]$lines.Add("## Available Skills")
    [void]$lines.Add("")
    [void]$lines.Add("<!-- markdown" + "lint-disable MD013 -->")
    [void]$lines.Add("")

    $skillsRoot = Join-Path $script:RepoRoot ".llm/skills"
    if (-not (Test-Path -LiteralPath $skillsRoot)) {
        return ($lines -join "`n") + "`n"
    }

    $paths = [string[]]@(
        [System.IO.Directory]::EnumerateFiles($skillsRoot, "SKILL.md", [System.IO.SearchOption]::AllDirectories) |
            ForEach-Object { ConvertTo-GitRelativePath -Path $_ }
    )
    [array]::Sort($paths, [System.StringComparer]::Ordinal)

    foreach ($path in $paths) {
        $absolutePath = [IO.Path]::GetFullPath($path, $script:RepoRoot)
        try {
            $content = [System.IO.File]::ReadAllText($absolutePath)
        } catch {
            continue
        }
        $metadata = Get-SkillMetadataFromText -Content $content
        if ($null -ne $metadata) {
            $relativePath = $path.Substring(".llm/skills/".Length)
            [void]$lines.Add("- [$($metadata.Title)]($relativePath) (``$($metadata.Name)``) — $($metadata.Description)")
        }
    }

    [void]$lines.Add("")
    [void]$lines.Add("<!-- markdown" + "lint-enable MD013 -->")

    ($lines -join "`n") + "`n"
}

# Body-only edits cannot change the catalog. Compare all catalog metadata
# using the same parser as generation; batch both tree sides in one blob read.
function Test-SkillsIndexMetadataUnchanged {
    param(
        [Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$ChangedSkillFiles,
        [switch]$UseWorktree
    )
    if ($ChangedSkillFiles.Count -eq 0 -or $ChangedSkillFiles -ccontains ".llm/skills/index.md") {
        return $false
    }
    $diffArgs = if ($UseWorktree) { @() } else { @("--cached") }
    $raw = Invoke-Native -FileName "git" -Arguments (@("diff", "--raw", "--no-abbrev", "--no-renames", "-z") + $diffArgs + @("HEAD", "--") + $ChangedSkillFiles)
    if ($raw.ExitCode -ne 0) {
        if ($raw.Output -match "unknown revision|bad revision|ambiguous argument 'HEAD'|Not a valid object name HEAD") { return $false }
        throw "git diff skill metadata check failed:`n$($raw.Output)"
    }
    $records = $raw.Stdout.Split([char]0, [StringSplitOptions]::RemoveEmptyEntries)
    if ($records.Length % 2 -ne 0) { return $false }
    $entries = [Collections.Generic.Dictionary[string, object]]::new([StringComparer]::Ordinal)
    $objects = [Collections.Generic.List[string]]::new()
    for ($index = 0; $index -lt $records.Length; $index += 2) {
        $fields = $records[$index].TrimStart(':').Split(' ', [StringSplitOptions]::RemoveEmptyEntries)
        $path = $records[$index + 1]
        if ($fields.Length -ne 5 -or $fields[4] -cne 'M' -or $fields[0] -cne $fields[1] -or $fields[0] -cnotin @('100644', '100755') -or $ChangedSkillFiles -cnotcontains $path) {
            return $false
        }
        $entries[$path] = @{ Path = $path; Old = $fields[2]; New = $fields[3] }
        $objects.Add($fields[2])
        if (-not $UseWorktree) { $objects.Add($fields[3]) }
    }
    # Missing entries include untracked files and inconsistent tree views.
    # Added/deleted/renamed skills and index/generator edits use full generation.
    if ($entries.Count -ne $ChangedSkillFiles.Count) { return $false }
    $texts = Get-IndexBlobTexts -ObjectIds $objects.ToArray() -AllowBudgetMiss
    if ($null -eq $texts) { return $false }
    $worktreeBytes = [long]0
    foreach ($entry in $entries.Values) {
        $oldText = $texts[$entry.Old]
        $newText = if ($UseWorktree) {
            $file = [IO.Path]::GetFullPath($entry.Path, $script:RepoRoot)
            $worktreeBytes += [IO.FileInfo]::new($file).Length
            if ($worktreeBytes -gt $script:MaxBatchedBlobBytes) { return $false }
            [IO.File]::ReadAllText($file)
        } else { $texts[$entry.New] }
        $oldMetadata = Get-SkillMetadataFromText -Content $oldText
        $newMetadata = Get-SkillMetadataFromText -Content $newText
        if ($null -eq $oldMetadata -or $null -eq $newMetadata) { return $false }
        foreach ($field in @('Name', 'Title', 'Description')) {
            if (-not [StringComparer]::Ordinal.Equals($oldMetadata.$field, $newMetadata.$field)) { return $false }
        }
        if ($UseWorktree) {
            $script:WorktreeTextCache[$entry.Path] = $newText
        } else {
            $script:IndexTextCache[$entry.Path] = $newText
        }
    }
    return $true
}

function Test-WorktreeSkillsIndexDefinitelyFresh {
    param([Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$ChangedSkillFiles)
    Test-SkillsIndexMetadataUnchanged -ChangedSkillFiles $ChangedSkillFiles -UseWorktree
}

function Test-StagedSkillsIndexDefinitelyFresh {
    param([Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$ChangedSkillFiles)
    Test-SkillsIndexMetadataUnchanged -ChangedSkillFiles $ChangedSkillFiles
}

function Get-SkillTitleFromText {
    param([AllowNull()][string]$Content)

    if ([string]::IsNullOrEmpty($Content)) {
        return ""
    }

    foreach ($line in $Content -split "`r?`n") {
        if ($line.StartsWith("# Skill:")) {
            return $line.Substring("# Skill:".Length).Trim()
        }
    }

    ""
}

function Test-SkillsIndexCoversChangedSkills {
    param(
        [Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$ChangedSkillFiles,
        [switch]$UseWorktree
    )

    $indexText = if ($UseWorktree) {
        Get-WorktreeText -Path ".llm/skills/index.md"
    } else {
        Get-PolicyText -Path ".llm/skills/index.md"
    }
    if ([string]::IsNullOrEmpty($indexText)) {
        return $false
    }

    $indexLines = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    foreach ($line in $indexText -split "`r?`n") {
        [void]$indexLines.Add($line)
    }

    $checked = 0
    foreach ($file in $ChangedSkillFiles) {
        if ($file -eq ".llm/skills/index.md") {
            continue
        }

        $relativePath = $file.Substring(".llm/skills/".Length)
        $content = if ($UseWorktree) {
            Get-WorktreeText -Path $file
        } else {
            Get-PolicyText -Path $file
        }
        $entryMarker = "]($relativePath) ("
        $matchingIndexEntries = @($indexLines | Where-Object { $_.Contains($entryMarker, [System.StringComparison]::Ordinal) })
        $checked++

        if ($null -eq $content) {
            if ($matchingIndexEntries.Count -gt 0) {
                return $false
            }
            continue
        }

        $metadata = Get-SkillMetadataFromText -Content $content
        if ($null -eq $metadata) {
            return $false
        }
        $expected = "- [$($metadata.Title)]($relativePath) (``$($metadata.Name)``) — $($metadata.Description)"

        if (-not $indexLines.Contains($expected)) {
            return $false
        }
    }

    $checked -gt 0
}

function Test-WorktreeMatchesIndexForPaths {
    param([Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$Paths)

    if ($Paths.Count -eq 0) {
        return $true
    }

    $result = Invoke-Native -FileName "git" -Arguments (@("diff", "--quiet", "--") + $Paths)
    if ($result.ExitCode -eq 0) {
        return $true
    }
    if ($result.ExitCode -eq 1) {
        return $false
    }

    throw "git diff worktree/index comparison failed:`n$($result.Output)"
}

function Repair-SkillsIndexIfNeeded {
    $changedSkillFiles = [string[]]@($script:StagedFiles | Where-Object {
            $_ -eq ".llm/skills/index.md" -or
            ($_.StartsWith(".llm/skills/") -and $_.EndsWith("/SKILL.md"))
        })
    $skillsToolingChanged = @($script:StagedFiles | Where-Object {
            $script:SkillsIndexToolingFiles -contains $_
        }).Count -gt 0
    $triggered = $skillsToolingChanged -or @($script:StagedFiles | Where-Object {
            $_ -eq ".llm/skills/index.md" -or
            ($_.StartsWith(".llm/skills/") -and $_.EndsWith("/SKILL.md"))
        }).Count -gt 0
    if (-not $triggered) {
        Skip "Skills index freshness" "no skills index inputs staged"
        return
    }

    $indexCoversChangedSkills = $false
    if (
        (-not $skillsToolingChanged) -and
        ($script:StagedFiles -contains ".llm/skills/index.md")
    ) {
        if ($script:InspectWorktree) {
            $indexCoversChangedSkills = Test-SkillsIndexCoversChangedSkills -ChangedSkillFiles $changedSkillFiles
        } elseif ($script:UseWorktreeTextForStagedFiles) {
            $indexCoversChangedSkills = Test-SkillsIndexCoversChangedSkills -ChangedSkillFiles $changedSkillFiles -UseWorktree
        } else {
            Add-IndexTextCache -Pathspecs ([string[]]@((".llm/skills/index.md") + $changedSkillFiles))
            $indexCoversChangedSkills = Test-SkillsIndexCoversChangedSkills -ChangedSkillFiles $changedSkillFiles
        }
    }

    if ($indexCoversChangedSkills) {
        Pass "Skills index freshness"
        return
    }

    if ($script:InspectWorktree) {
        if (
            (-not $skillsToolingChanged) -and
            (Test-WorktreeSkillsIndexDefinitelyFresh -ChangedSkillFiles $changedSkillFiles)
        ) {
            Pass "Skills index freshness"
            return
        }

        try {
            $expected = New-WorktreeSkillsIndexContent
        } catch {
            Fail "Skills index freshness" $_.Exception.Message
            return
        }
        $actual = Get-WorktreeText -Path ".llm/skills/index.md"
        if ($null -eq $actual) { $actual = "" }

        if ($actual -eq $expected) {
            Pass "Skills index freshness"
            return
        }

        $indexPath = Join-Path $script:RepoRoot ".llm/skills/index.md"
        [System.IO.File]::WriteAllText($indexPath, $expected, [System.Text.UTF8Encoding]::new($false))
        $script:WorktreeTextCache[".llm/skills/index.md"] = $expected
        Pass "Skills index freshness (auto-repaired)"
        return
    }

    if (
        (-not $skillsToolingChanged) -and
        (Test-StagedSkillsIndexDefinitelyFresh -ChangedSkillFiles $changedSkillFiles)
    ) {
        Pass "Skills index freshness"
        return
    }

    try {
        $expected = New-SkillsIndexContent
    } catch {
        Fail "Skills index freshness" $_.Exception.Message
        return
    }
    $actual = Get-IndexText -Path ".llm/skills/index.md"
    if ($null -eq $actual) { $actual = "" }

    if ($actual -eq $expected) {
        Pass "Skills index freshness"
        return
    }

    $canUpdateWorktree = Test-WorktreeTextMatchesIndexText -Path ".llm/skills/index.md" -IndexContent $actual
    if (-not $canUpdateWorktree) {
        Fail "Skills index freshness" "Unable to auto-repair .llm/skills/index.md because the working tree has unstaged edits. Run scripts/generate-skills-index.sh before committing."
        return
    }

    $expectedHash = Set-IndexText -Path ".llm/skills/index.md" -Content $expected
    $updatedHash = Get-IndexObjectId -Path ".llm/skills/index.md"

    if ($updatedHash -eq $expectedHash) {
        Set-WorktreeText -Path ".llm/skills/index.md" -Content $expected
        Pass "Skills index freshness (auto-repaired)"
    } else {
        Fail "Skills index freshness" "Unable to regenerate .llm/skills/index.md."
    }
}

# ---------------------------------------------------------------------------
# Doc version sync (auto-repair)
#
# Cargo.toml [package].version is the single source of truth for the crate
# version. A version bump must propagate to the human-facing docs that quote it,
# or scripts/check-doc-consistency.sh (run in CI and run-local-ci) fails. This
# check regenerates those quoted versions from Cargo.toml and re-stages them, so
# a bump can never land a stale doc and break CI.
#
# SITES (must mirror the version-sync section of
# scripts/check-doc-consistency.sh; the parity is locked by
# tests/doc_consistency_policy_tests.rs):
#   - docs/library-usage.md : signal-fish-server = "X"
#                             signal-fish-server = { version = "X", ... }
#   - .llm/context.md       : - **Version:** X
# Dependency lines containing a <version> placeholder are intentionally left
# untouched, matching the checker.
function Read-CargoPackageVersion {
    param([Parameter(Mandatory = $true)][AllowEmptyString()][AllowNull()][string]$CargoTomlText)

    if ([string]::IsNullOrEmpty($CargoTomlText)) {
        return $null
    }

    # Mirror read_cargo_package_version() in scripts/check-doc-consistency.sh:
    # the first `version = "..."` inside the [package] table, and only there.
    $inPackage = $false
    foreach ($rawLine in ($CargoTomlText -split "`n")) {
        $line = $rawLine.TrimEnd("`r")
        if ($line -match '^\s*\[package\]\s*$') {
            $inPackage = $true
            continue
        }
        if ($line -match '^\s*\[[^\]]+\]\s*$') {
            $inPackage = $false
            continue
        }
        if ($inPackage -and $line -match '^\s*version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    $null
}

function Get-DocVersionSyncedContent {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$Content,
        [Parameter(Mandatory = $true)][string]$Version
    )

    switch ($Path) {
        "docs/library-usage.md" {
            # Rewrite the version inside any signal-fish-server dependency
            # assignment, both the plain (= "X") and table
            # (= { version = "X", ... }) forms. The leading group captures
            # everything up to and including the opening quote; [^"<]+ matches
            # the version without spanning the closing quote and without
            # matching <version> placeholders. Line-ending bytes stay outside
            # the match, so LF/CRLF is preserved verbatim.
            return [regex]::Replace(
                $Content,
                '(signal-fish-server[ \t]*=[ \t]*(?:\{[^}\r\n]*?\bversion[ \t]*=[ \t]*)?")[^"<]+(")',
                { param($m) "$($m.Groups[1].Value)$Version$($m.Groups[2].Value)" })
        }
        ".llm/context.md" {
            # Rewrite the exact metadata line. [^\r\n]* stops before the line
            # ending so LF/CRLF is preserved verbatim.
            return [regex]::Replace(
                $Content,
                '(?m)^(- \*\*Version:\*\* )[^\r\n]*',
                { param($m) "$($m.Groups[1].Value)$Version" })
        }
        default {
            return $Content
        }
    }
}

# Report the residual reason the CI checker (scripts/check-doc-consistency.sh)
# would STILL reject $Content after an auto-sync attempt, or $null if it is
# compliant. This keeps the hook honest: it must never report success on a
# state CI rejects (e.g. a path/git dependency with no version key to rewrite,
# or a context.md whose required version line was deleted entirely and cannot
# be re-synthesized). Mirrors the checker's per-file rules.
function Get-DocVersionResidualProblem {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$Content,
        [Parameter(Mandatory = $true)][string]$Version
    )

    switch ($Path) {
        "docs/library-usage.md" {
            # Mirror validate_signal_fish_dependency_versions() in
            # scripts/check-doc-consistency.sh EXACTLY: parse each
            # signal-fish-server dependency line's version (table form first,
            # then plain form) and require it to equal the crate version.
            # A <version> placeholder is exempt; a line with no extractable
            # version (path/git dep) is unfixable. We extract-and-compare rather
            # than substring-test so a version-less line that merely mentions
            # the crate version elsewhere (e.g. a git tag) is still flagged.
            $unfixable = [System.Collections.Generic.List[string]]::new()
            foreach ($match in [regex]::Matches($Content, '(?m)^.*signal-fish-server[ \t]*=.*$')) {
                $line = $match.Value
                if ($line -match '<version>') {
                    continue
                }
                $observed = $null
                $tableForm = [regex]::Match($line, 'signal-fish-server[ \t]*=[ \t]*\{[^}]*version[ \t]*=[ \t]*"([^"]+)"')
                if ($tableForm.Success) {
                    $observed = $tableForm.Groups[1].Value
                } else {
                    $plainForm = [regex]::Match($line, 'signal-fish-server[ \t]*=[ \t]*"([^"]+)"')
                    if ($plainForm.Success) {
                        $observed = $plainForm.Groups[1].Value
                    }
                }
                if ($null -eq $observed -or $observed -ne $Version) {
                    [void]$unfixable.Add($line)
                }
            }
            if ($unfixable.Count -gt 0) {
                return "docs/library-usage.md has a signal-fish-server dependency line that cannot be auto-synced to $Version (e.g. a path/git dependency without a version key). Fix it by hand:`n  $($unfixable -join "`n  ")"
            }
            return $null
        }
        ".llm/context.md" {
            # The checker requires the exact line; if it was deleted entirely the
            # regex has nothing to rewrite and we must not silently pass.
            $expectedLine = "- **Version:** $Version"
            foreach ($line in ($Content -split "`n")) {
                if ($line.TrimEnd("`r") -eq $expectedLine) {
                    return $null
                }
            }
            return ".llm/context.md is missing the required line '$expectedLine' and cannot be auto-created. Add it under the project identity section."
        }
        default {
            return $null
        }
    }
}

function Repair-DocVersionsIfNeeded {
    param([Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$ChangedFiles)

    # Only meaningful when the crate version or a tracked version-doc changed.
    # Mirrors the trigger gate of Repair-SkillsIndexIfNeeded so the common
    # commit pays no extra git calls.
    $triggerFiles = @("Cargo.toml") + $script:DocVersionSyncFiles
    if (@($ChangedFiles | Where-Object { $triggerFiles -contains $_ }).Count -eq 0) {
        Skip "Doc version sync" "no Cargo.toml or version-doc changes"
        return
    }

    $cargoText = Get-PolicyText -Path "Cargo.toml"
    $version = Read-CargoPackageVersion -CargoTomlText $cargoText
    if ([string]::IsNullOrEmpty($version)) {
        Skip "Doc version sync" "Cargo.toml [package].version not readable"
        return
    }

    $repaired = [System.Collections.Generic.List[string]]::new()
    foreach ($path in $script:DocVersionSyncFiles) {
        $actual = Get-PolicyText -Path $path
        if ($null -eq $actual) {
            # File not tracked in this commit / not present: nothing to sync.
            continue
        }

        $expected = Get-DocVersionSyncedContent -Path $path -Content $actual -Version $version

        $problem = Get-DocVersionResidualProblem -Path $path -Content $expected -Version $version
        if ($null -ne $problem) {
            Fail "Doc version sync" $problem
            return
        }

        if ($expected -eq $actual) {
            continue
        }

        if ($script:InspectWorktree) {
            $absolutePath = [IO.Path]::GetFullPath($path, $script:RepoRoot)
            [System.IO.File]::WriteAllText($absolutePath, $expected, [System.Text.UTF8Encoding]::new($false))
            $script:WorktreeTextCache[$path] = $expected
            [void]$repaired.Add($path)
            continue
        }

        $canUpdateWorktree = Test-WorktreeTextMatchesIndexText -Path $path -IndexContent $actual
        if (-not $canUpdateWorktree) {
            Fail "Doc version sync" "Unable to auto-sync $path because the working tree has unstaged edits. Update the file before committing."
            return
        }

        $expectedHash = Set-IndexText -Path $path -Content $expected
        $updatedHash = Get-IndexObjectId -Path $path
        if ($updatedHash -ne $expectedHash) {
            Fail "Doc version sync" "Unable to re-stage $path with crate version $version."
            return
        }
        Set-WorktreeText -Path $path -Content $expected
        [void]$repaired.Add($path)
    }

    if ($repaired.Count -gt 0) {
        if (-not $script:InspectWorktree -and $null -ne $script:PendingChangelogFiles) {
            # A re-staged repair can remove a path from the changelog input.
            $pending = $script:PendingChangelogFiles
            $script:PendingChangelogFiles = $null
            Remove-PendingGit -Pending $pending
        }
        Pass "Doc version sync (auto-repaired: $($repaired -join ', '))"
    } else {
        Pass "Doc version sync"
    }
}

# ---------------------------------------------------------------------------
# Changelog gate (fail-closed mirror)
#
# Non-internal changes require a CHANGELOG.md entry under '## [Unreleased]'.
# The gate lives in is_internal_path() plus section 4 of
# scripts/check-doc-consistency.sh and is enforced by the hosted Doc
# Consistency job after push. This check mirrors it so a missing entry fails
# at commit time instead of one CI round-trip later (issue #700: PR #699 paid
# exactly that round-trip).
#
# In staged mode the changed set comes from the same --diff-filter as the
# checker's collect_changed_files(), so a staged `git rm CHANGELOG.md` cannot
# pose as changelog accompaniment and a staged deletion of a non-internal
# path cannot trip the gate. In -Worktree mode the set is the policy-tree
# state: the preflight predicts the gate outcome for a tree committed as-is,
# and the staged hook stays the authoritative last-resort guard at commit
# time.
# ---------------------------------------------------------------------------
function Get-ChangelogGateChangedFiles {
    # The unary comma keeps an empty changed set a collection across the
    # function boundary: a bare `return @()` unrolls to $null at the call
    # site and fails Test-ChangelogGate's parameter binding on a clean tree.
    if ($script:InspectWorktree) {
        return ,([string[]]@($script:StagedFiles))
    }

    $arguments = @("diff", "--cached", "--name-only", "-z", "--diff-filter=ACMRTUXB")
    $pending = $script:PendingChangelogFiles
    $script:PendingChangelogFiles = $null
    $result = if ($null -eq $pending) {
        Invoke-Git -Arguments $arguments
    } else {
        Wait-PendingGit -Pending $pending -GitArguments $arguments
    }
    if ([string]::IsNullOrEmpty($result.Stdout)) {
        return ,([string[]]@())
    }

    return ,($result.Stdout.Split([char]0, [System.StringSplitOptions]::RemoveEmptyEntries))
}

function Test-ChangelogGateInternalPath {
    param([Parameter(Mandatory = $true)][AllowEmptyString()][string]$Path)

    foreach ($glob in $script:ChangelogInternalPathGlobs) {
        # -clike keeps the classification case-sensitive like the bash
        # `case` statement it mirrors.
        if ($Path -clike $glob) {
            return $true
        }
    }

    $false
}

. (Join-Path $PSScriptRoot "rust-documentation.ps1")

$script:PrefetchedWorktreeRustBlobs = $null

function ConvertFrom-ChangelogRawDiff {
    param([string]$RawDiff)

    $entries = [System.Collections.Generic.Dictionary[string, object]]::new([StringComparer]::Ordinal)
    $records = $RawDiff.Split([char]0, [StringSplitOptions]::RemoveEmptyEntries)
    if ($records.Length % 2 -ne 0) { throw "Incomplete raw Git diff" }
    for ($index = 0; $index -lt $records.Length; $index += 2) {
        $fields = $records[$index].TrimStart(':').Split(' ', [StringSplitOptions]::RemoveEmptyEntries)
        if ($fields.Length -ne 5) { throw "Invalid raw Git diff record" }
        $entries.Add($records[$index + 1], @{
            Old = $fields[2]
            New = $fields[3]
            Reject = $fields[0] -cne $fields[1] -or $fields[0] -cnotin @('100644', '100755')
        })
    }
    $entries
}

function Initialize-WorktreeRustChangelog {
    $pending = $script:PendingChangelogRustDiff
    $script:PendingChangelogRustDiff = $null
    $raw = Wait-PendingGit -Pending $pending -GitArguments @('diff', '--raw', 'HEAD') -AllowFailure
    if ($raw.ExitCode -ne 0) { return }

    try {
        $entries = ConvertFrom-ChangelogRawDiff -RawDiff $raw.Stdout
        if ($entries.ContainsKey('CHANGELOG.md') -or $entries.ContainsKey('.github/internal-refactor.json')) { return }

        # Read only immutable HEAD blobs before worktree discovery finishes.
        # The gate still reads the selected worktree files from disk.
        $objectIds = [System.Collections.Generic.List[string]]::new()
        foreach ($path in $entries.Keys) {
            $entry = $entries[$path]
            if (-not $entry.Reject -and $path.EndsWith('.rs', [StringComparison]::Ordinal) -and
                -not (Test-ChangelogGateInternalPath -Path $path)) {
                $objectIds.Add($entry.Old)
            }
        }
        if ($objectIds.Count -ge 3) {
            $script:PrefetchedWorktreeRustBlobs = Get-IndexBlobTexts -ObjectIds $objectIds.ToArray() -SingleProcess -AllowBudgetMiss
        }
    } catch {
        # The regular gate still checks any path that did not get cached.
    }
}

function Get-ChangelogRustTextCache {
    param([AllowEmptyCollection()][string[]]$Paths)

    $cache = [System.Collections.Generic.Dictionary[string, object]]::new([StringComparer]::Ordinal)
    if ($Paths.Count -lt 3) { return $cache }
    try {
        $entriesByPath = if ($script:InspectWorktree -and $script:WorktreeRustEntries.Count -gt 0) { $script:WorktreeRustEntries } else { $null }
        if ($null -eq $entriesByPath) {
            $diffArgs = if ($script:InspectWorktree) { @() } else { @("--cached") }
            $arguments = @("--literal-pathspecs", "diff", "--raw", "--no-abbrev", "--no-renames", "-z") + $diffArgs + @("HEAD", "--") + $Paths
            $pending = $script:PendingChangelogRustDiff
            $script:PendingChangelogRustDiff = $null
            $raw = if ($null -eq $pending) {
                Invoke-Native -FileName git -Arguments $arguments
            } else {
                Wait-PendingGit -Pending $pending -GitArguments $arguments -AllowFailure
            }
            if ($raw.ExitCode -ne 0) { return $cache }
            $entriesByPath = ConvertFrom-ChangelogRawDiff -RawDiff $raw.Stdout
        }

        $entries = [System.Collections.Generic.List[object]]::new()
        $objects = [System.Collections.Generic.List[string]]::new()
        foreach ($path in $Paths) {
            if (-not $entriesByPath.ContainsKey($path)) { continue }
            $entry = $entriesByPath[$path]
            if ($entry.Reject) {
                $cache[$path] = @{ Reject = $true }
                continue
            }
            $entries.Add(@{ Path = $path; Old = $entry.Old; New = $entry.New })
            $objects.Add($entry.Old)
            if (-not $script:InspectWorktree) { $objects.Add($entry.New) }
        }
        if ($objects.Count -eq 0) { return $cache }
        $texts = if ($script:InspectWorktree) { $script:PrefetchedWorktreeRustBlobs } else { $null }
        if ($null -eq $texts -or @($objects | Where-Object { -not $texts.ContainsKey($_) }).Count -gt 0) {
            $texts = Get-IndexBlobTexts -ObjectIds $objects.ToArray() -SingleProcess
        }
        $retainedBytes = [long]0
        if ($script:InspectWorktree) {
            foreach ($entry in $entries) {
                $oldBytes = [Text.Encoding]::UTF8.GetByteCount($texts[$entry.Old])
                if ($oldBytes -gt $script:MaxBatchedBlobBytes - $retainedBytes) { $cache.Clear(); return $cache }
                $retainedBytes += $oldBytes
            }
        }
        foreach ($entry in $entries) {
            if ($script:InspectWorktree) {
                $reader = [IO.File]::OpenText([IO.Path]::GetFullPath($entry.Path, $script:RepoRoot))
                try {
                    if ($reader.BaseStream.Length -gt $script:MaxBatchedBlobBytes - $retainedBytes) { $cache.Clear(); return $cache }
                    $newContent = $reader.ReadToEnd()
                } finally {
                    $reader.Dispose()
                }
                $newBytes = [Text.Encoding]::UTF8.GetByteCount($newContent)
                if ($newBytes -gt $script:MaxBatchedBlobBytes - $retainedBytes) { $cache.Clear(); return $cache }
                $retainedBytes += $newBytes
            } else {
                $newContent = $texts[$entry.New]
            }
            $cache[$entry.Path] = @{ Reject = $false; Old = $texts[$entry.Old]; New = $newContent }
        }
    } catch {
        $cache.Clear()
    }
    return $cache
}

function Test-FileDiffIsTestOnly {
    param(
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$Path,
        [AllowNull()][object]$CachedContent = $null
    )

    if (-not $Path.EndsWith(".rs", [System.StringComparison]::Ordinal)) {
        return $false
    }

    if ($null -ne $CachedContent) {
        if ($CachedContent.Reject) { return $false }
        if (Test-RustDocumentationOnlyChange -OldContent $CachedContent.Old -NewContent $CachedContent.New) { return $true }
    }

    # Mode-aware tree selection: hunks and content must describe the same
    # trees. The staged gate diffs the index against HEAD, so both content
    # sides come from those blobs; the -Worktree preflight predicts the gate
    # for the tree committed as-is, so it diffs the working tree against
    # HEAD and reads the new side from disk.
    $diffArgs = if ($script:InspectWorktree) { @() } else { @("--cached") }
    $diff = Invoke-Native -FileName "git" -Arguments (@("diff") + $diffArgs + @("HEAD", "-U0", "--", $Path))
    if ($diff.ExitCode -ne 0 -or [string]::IsNullOrEmpty($diff.Stdout) -or -not $diff.Stdout.Contains("@@ ") -or $diff.Stdout -cmatch '(?m)^(?:old|new) mode ') {
        return $false
    }

    if ($script:InspectWorktree) {
        $newLines = Get-Content -LiteralPath $Path -ErrorAction SilentlyContinue
    } else {
        $newBlob = Invoke-Native -FileName "git" -Arguments @("show", ":$Path")
        if ($newBlob.ExitCode -ne 0) {
            return $false
        }
        $script:IndexTextCache[$Path] = $newBlob.Stdout
        $newLines = $newBlob.Stdout -split "`n"
    }
    $oldResult = Invoke-Native -FileName "git" -Arguments @("show", "HEAD:$Path")
    if ($null -eq $newLines -or $oldResult.ExitCode -ne 0) {
        return $false
    }
    $script:HeadTextCache[$Path] = $oldResult.Stdout
    $oldLines = $oldResult.Stdout -split "`n"
    $newContent = if ($script:InspectWorktree) { [System.IO.File]::ReadAllText(([IO.Path]::GetFullPath($Path, $script:RepoRoot))) } else { $newBlob.Stdout }
    if (Test-RustDocumentationOnlyChange -OldContent $oldResult.Stdout -NewContent $newContent) {
        return $true
    }

    # File-final layout convention: the last top-level `#[cfg(test)]` marker
    # opens the test module and no top-level item follows it. Between the
    # marker and the module, blank lines, attributes, and comments may
    # appear. After the module opens, only blank lines, indented lines, and
    # closing punctuation may continue at column 0 — anything else (a later
    # item, keyword- or macro-led) means the module is not file-final and
    # the file forfeits the exemption.
    function Test-SideLayout {
        param([string[]]$Side)
        $sideMarkerIdx = -1
        for ($i = $Side.Count - 1; $i -ge 0; $i--) {
            if ($Side[$i].TrimEnd().TrimEnd("`r") -ceq '#[cfg(test)]') {
                $sideMarkerIdx = $i
                break
            }
        }
        if ($sideMarkerIdx -lt 0) {
            return $false
        }

        $sawModule = $false
        for ($i = $sideMarkerIdx + 1; $i -lt $Side.Count; $i++) {
            $text = $Side[$i].TrimEnd("`r")
            if (-not $sawModule) {
                if ($text.Length -eq 0 -or $text -cmatch '^(\s|#|//|/\*|\*)') {
                    continue
                }
                if ($text -cmatch '^mod ') {
                    $sawModule = $true
                    continue
                }
                return $false
            }
            if ($text.Length -gt 0 -and -not ($text -cmatch '^(\s|\}|;|\)|//|/\*|\*|#)')) {
                return $false
            }
        }
        $sawModule
    }

    if (-not (Test-SideLayout $newLines)) {
        return $false
    }

    # The old side keys the deletion rule. When the base file had a test
    # module, it must also satisfy the file-final convention and deletions
    # are keyed on the old marker. When it had none, there is no test region
    # to delete from and every non-blank deletion is a production change.
    $oldMarker = 0
    for ($i = $oldLines.Count - 1; $i -ge 0; $i--) {
        if ($oldLines[$i].TrimEnd().TrimEnd("`r") -ceq '#[cfg(test)]') {
            $oldMarker = $i + 1
            break
        }
    }
    $oldHasMarker = $oldMarker -ge 1
    if ($oldHasMarker -and -not (Test-SideLayout $oldLines)) {
        return $false
    }

    $newMarker = 0
    for ($i = $newLines.Count - 1; $i -ge 0; $i--) {
        if ($newLines[$i].TrimEnd().TrimEnd("`r") -ceq '#[cfg(test)]') {
            $newMarker = $i + 1
            break
        }
    }
    if ($newMarker -lt 1) {
        return $false
    }

    # Any non-blank changed line outside the test-module region keeps the
    # file in scope: additions are keyed on the new-file marker, deletions
    # on the old-file marker (or refused outright when the base file had no
    # test module). Walk the hunk bodies tracking absolute line numbers
    # (each "@@ -o[,n] +s[,len] @@" header reports the first body line on
    # both sides), so a hunk that merely begins with the blank separators
    # ahead of an added test module still qualifies while any production
    # edit refuses.
    $newLine = 0
    $oldLine = 0
    $inBody = $false
    foreach ($line in ($diff.Stdout -split "`n")) {
        $text = $line.TrimEnd("`r")
        # Every "@@" header resets the counters, so multi-hunk diffs re-sync
        # exactly like the bash walk.
        if ($text.StartsWith('@@', [System.StringComparison]::Ordinal)) {
            if ($text -cnotmatch '-(\d+)') {
                return $false
            }
            $oldLine = [int]$Matches[1]
            if ($text -cnotmatch '\+(\d+)') {
                return $false
            }
            $newLine = [int]$Matches[1]
            $inBody = $true
            continue
        }
        if (-not $inBody) {
            continue
        }
        if ($text.StartsWith('\', [System.StringComparison]::Ordinal)) {
            # "\ No newline at end of file"
            continue
        }
        if ($text.StartsWith('+', [System.StringComparison]::Ordinal)) {
            if ($text.Trim().Length -gt 1 -and $newLine -lt $newMarker) {
                return $false
            }
            $newLine++
        } elseif ($text.StartsWith('-', [System.StringComparison]::Ordinal)) {
            if ($text.Trim().Length -gt 1) {
                if (-not $oldHasMarker) {
                    return $false
                }
                if ($oldLine -lt $oldMarker) {
                    return $false
                }
            }
            $oldLine++
        } else {
            $newLine++
            $oldLine++
        }
    }

    $true
}

function Test-ChangelogContentVisibility {
    # Always lint the index blob, even when CHANGELOG.md has no changed path.
    # Only an absent blob skips the content policy.
    $pending = $script:PendingChangelogBlob
    $script:PendingChangelogBlob = $null
    $blob = if ($null -eq $pending) {
        Invoke-Native -FileName "git" -Arguments @("show", ":CHANGELOG.md")
    } else {
        Wait-PendingGit -Pending $pending -GitArguments @("show", ":CHANGELOG.md") -AllowFailure
    }
    if ($blob.ExitCode -ne 0) {
        Skip "Changelog content" "CHANGELOG.md not staged"
        return
    }

    $inUnreleased = $false
    $lineNumber = 0
    $violations = [System.Collections.Generic.List[string]]::new()
    # The one-line layout rule applies to new entries (issue #2059), so check
    # it only when CHANGELOG.md is part of the change. Older commit replays
    # and commits that leave the changelog untouched keep the content
    # visibility and heading rules.
    $enforceSingleLineLayout = @($script:StagedFiles) -ccontains "CHANGELOG.md"
    # Keep-a-Changelog kinds repeat across releases, and markdownlint's MD024
    # (siblings_only) only forbids repeats among siblings of one section. The
    # hosted Markdown Lint job owns the whole-repo rule; this check owns the
    # high-traffic [Unreleased] section so a duplicate-kind heading fails at
    # commit time instead of in CI (observed: a second "### Changed" under
    # [Unreleased] passed the pre-push changelog checks, then failed
    # hosted MD024 on PR #737).
    $unreleasedHeadings = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::Ordinal)
    foreach ($line in ($blob.Stdout -split "`n")) {
        $lineNumber++
        $text = $line.TrimEnd("`r")
        if ($text -ceq '## [Unreleased]') {
            $inUnreleased = $true
            continue
        }
        if ($inUnreleased -and $text.StartsWith('## [', [System.StringComparison]::Ordinal)) {
            $inUnreleased = $false
            continue
        }
        if (-not $inUnreleased) {
            continue
        }
        if ([string]::IsNullOrWhiteSpace($text)) {
            continue
        }
        if ($text.StartsWith('### ', [System.StringComparison]::Ordinal)) {
            if (-not $unreleasedHeadings.Add($text)) {
                $violations.Add("$text is a duplicate heading under [Unreleased]; append its bullets to the existing section instead")
            }
            continue
        }
        if (-not $text.StartsWith('- ', [System.StringComparison]::Ordinal)) {
            if ($enforceSingleLineLayout) {
                $violations.Add("line $lineNumber must stay on one line (no wrapped text): $text")
            }
            continue
        }
        foreach ($pattern in $script:ChangelogForbiddenBulletRes) {
            if ($text -imatch $pattern) {
                $violations.Add($text)
                break
            }
        }
    }

    if ($violations.Count -gt 0) {
        $violationDetails = @($violations | ForEach-Object { "  - $_" }) -join "`n"
        $message = @(
            "[Unreleased] entry rules violated:",
            $violationDetails,
            "Duplicate headings break MD024 (siblings_only); bullets must describe user-visible change only (issue #722); entries stay on one line when CHANGELOG.md changes (issue #2059)."
        ) -join "`n"
        Fail "Changelog content" $message
        return
    }

    Pass "Changelog content"
}

function Test-ChangelogGate {
    param([Parameter(Mandatory = $true)][AllowEmptyCollection()][string[]]$ChangedFiles)

    try {
        $mode = if ($script:InspectWorktree) { "Worktree" } else { "Staged" }
        $refactorPaths = [string[]]@()
        if ($ChangedFiles -ccontains ".github/internal-refactor.json") {
            $refactorPaths = Get-InternalRefactorExemptions -Mode $mode -ChangeAlreadyObserved
        }
    } catch {
        Fail "Changelog gate" $_.Exception.Message
        return
    }

    # -cne and -ccontains keep the CHANGELOG.md comparisons case-sensitive
    # like the checker's [ "$path" = "CHANGELOG.md" ] tests.
    $nonInternal = @($ChangedFiles | Where-Object {
            $_ -cne "CHANGELOG.md" -and -not (Test-ChangelogGateInternalPath -Path $_)
        })

    if ($nonInternal.Count -eq 0) {
        Skip "Changelog gate" "no non-internal changed files"
        return
    }

    if ($ChangedFiles -ccontains "CHANGELOG.md") {
        Pass "Changelog gate"
        return
    }

    # Test-module-only Rust diffs are internal work, not changelog material
    # (issue #722); the checker applies the same exemption.
    $rustPaths = [string[]]@($nonInternal | Where-Object { $_.EndsWith('.rs', [StringComparison]::Ordinal) -and $refactorPaths -cnotcontains $_ })
    $rustTexts = Get-ChangelogRustTextCache -Paths $rustPaths
    $remaining = @($nonInternal | Where-Object {
        $cached = if ($rustTexts.ContainsKey($_)) { $rustTexts[$_] } else { $null }
        $refactorPaths -cnotcontains $_ -and -not (Test-FileDiffIsTestOnly -Path $_ -CachedContent $cached)
    })
    if ($remaining.Count -eq 0) {
        Pass "Changelog gate"
        return
    }

    $offenders = ($remaining | ForEach-Object { "  - $_" }) -join "`n"
    Fail "Changelog gate" (@(
            "Non-internal changed files without a CHANGELOG.md update:",
            $offenders,
            "Add a Keep a Changelog entry under '## [Unreleased]' for user-facing impact.",
            "Rust diffs confined to a file's trailing test module (at or after its last top-level #[cfg(test)] line) classify as internal.",
            "For reviewed internal changes such as dev-only allocation probes, declare the exact before and after blobs in .github/internal-refactor.json.",
            "See docs/development.md#internal-refactors-without-release-notes."
        ) -join "`n")
}

function Test-LlmFileSizes {
    if ($null -ne $script:PreloadError) {
        Skip "LLM file sizes" "staged content preload failed"
        return
    }

    $llmFiles = @($script:StagedFiles | Where-Object {
            $_.StartsWith(".llm/") -and
            $_.EndsWith(".md") -and
            $_ -ne ".llm/skills/index.md"
        })
    if ($llmFiles.Count -eq 0) {
        Skip "LLM file sizes" "no checked .llm/*.md files staged"
        return
    }

    $violations = [System.Collections.Generic.List[string]]::new()
    $useWorktreeText = $script:InspectWorktree -or $script:UseWorktreeTextForStagedFiles

    foreach ($file in $llmFiles) {
        $content = if ($useWorktreeText) {
            Get-WorktreeText -Path $file
        } else {
            Get-PolicyText -Path $file
        }
        if ($null -eq $content) {
            continue
        }
        $lineCount = Get-LineCount -Text $content
        if ($lineCount -gt 300) {
            [void]$violations.Add("${file}: ${lineCount} lines")
        }
    }

    if ($violations.Count -gt 0) {
        Fail "LLM file sizes" "Split oversized .llm files to 300 lines or fewer.`n$($violations -join "`n")"
    } else {
        Pass "LLM file sizes"
    }
}

function Mask-ReadmeRange {
    param(
        [Parameter(Mandatory = $true)][char[]]$Characters,
        [Parameter(Mandatory = $true)][int]$Start,
        [Parameter(Mandatory = $true)][int]$End
    )
    for ($index = $Start; $index -lt $End; $index++) {
        if ($Characters[$index] -ne "`n" -and $Characters[$index] -ne "`r") {
            $Characters[$index] = " "
        }
    }
}

function Get-ReadmeFenceBody {
    param(
        [AllowEmptyString()][string]$Line,
        [bool]$StripContainers = $true
    )
    $text = $Line
    if ($StripContainers) {
        while ($true) {
            if ($text -match '^ {0,3}> ?') {
                $text = $text.Substring($Matches[0].Length)
                continue
            }
            if ($text -match '^ {0,3}(?:[-+*]|\d{1,9}[.)]) +') {
                $text = $text.Substring($Matches[0].Length)
                continue
            }
            break
        }
    }
    $stripped = $text.TrimStart([char]' ')
    if (($text.Length - $stripped.Length) -gt 3) {
        return ""
    }
    return $stripped
}

function Get-ReadmeOpeningFence {
    param([AllowEmptyString()][string]$Line)
    $stripContainers = (($Line -match '^ {0,3}> ?') -or ($Line -match '^ {0,3}(?:[-+*]|\d{1,9}[.)]) +'))
    $body = Get-ReadmeFenceBody -Line $Line -StripContainers $stripContainers
    if ([string]::IsNullOrEmpty($body)) {
        return $null
    }
    $fence = $body[0]
    if ($fence -ne '`' -and $fence -ne '~') {
        return $null
    }
    $length = 0
    while ($length -lt $body.Length -and $body[$length] -eq $fence) {
        $length++
    }
    if ($length -lt 3) {
        return $null
    }
    if ($fence -eq '`' -and $body.Substring($length).Contains('`')) {
        return $null
    }
    [pscustomobject]@{
        Character = [char]$fence
        Length = [int]$length
        StripContainers = [bool]$stripContainers
    }
}

function Test-ReadmeClosingFence {
    param(
        [AllowEmptyString()][string]$Line,
        [char]$Fence,
        [int]$FenceLength,
        [bool]$StripContainers = $true
    )
    $body = Get-ReadmeFenceBody -Line $Line -StripContainers $StripContainers
    if ([string]::IsNullOrEmpty($body)) {
        return $false
    }
    $length = 0
    while ($length -lt $body.Length -and $body[$length] -eq $Fence) {
        $length++
    }
    if ($length -lt $FenceLength) {
        return $false
    }
    return [string]::IsNullOrWhiteSpace($body.Substring($length))
}

function Add-ReadmeCodeSpanRanges {
    param(
        [Parameter(Mandatory = $true)][string]$Text,
        [Parameter(Mandatory = $true)][int]$Start,
        [Parameter(Mandatory = $true)][int]$End,
        [Parameter(Mandatory = $true)][AllowEmptyCollection()][System.Collections.Generic.List[object]]$Ranges
    )
    if ($End -le $Start) {
        return
    }
    $block = $Text.Substring($Start, $End - $Start)
    $index = 0
    while ($index -lt $block.Length) {
        if ($block[$index] -ne '`') {
            $index++
            continue
        }

        # A backslash escapes an opening backtick, but backslashes are literal
        # inside a matched code span. Do not blank escaped closing runs.
        $backslashes = 0
        $position = $index - 1
        while ($position -ge 0 -and $block[$position] -eq '\') {
            $backslashes++
            $position--
        }
        if (($backslashes % 2) -eq 1) {
            $index++
            continue
        }

        $runEnd = $index
        while ($runEnd -lt $block.Length -and $block[$runEnd] -eq '`') {
            $runEnd++
        }
        $runLength = $runEnd - $index
        $closingStart = $runEnd
        $matched = $false
        while ($closingStart -lt $block.Length) {
            if ($block[$closingStart] -ne '`') {
                $closingStart++
                continue
            }
            $closingEnd = $closingStart
            while ($closingEnd -lt $block.Length -and $block[$closingEnd] -eq '`') {
                $closingEnd++
            }
            if (($closingEnd - $closingStart) -eq $runLength) {
                [void]$Ranges.Add([pscustomobject]@{
                        Start = [int]($Start + $index)
                        End = [int]($Start + $closingEnd)
                    })
                $index = $closingEnd
                $matched = $true
                break
            }
            $closingStart = $closingEnd
        }
        if (-not $matched) {
            $index = $runEnd
        }
    }
}

function Get-ReadmeMaskedText {
    param([Parameter(Mandatory = $true)][AllowEmptyString()][string]$Text)

    # Fences run first so an HTML comment opener inside a fenced block stays
    # literal code instead of hiding every later real badge.
    $characters = $Text.ToCharArray()
    $lines = $Text -split "`n"
    $offset = 0
    $fence = [char]0
    $fenceLength = 0
    $fenceStripContainers = $false
    foreach ($line in $lines) {
        $body = $line.TrimEnd("`r")
        if ($fence -ne [char]0) {
            Mask-ReadmeRange -Characters $characters -Start $offset -End ($offset + $line.Length)
            if (Test-ReadmeClosingFence -Line $body -Fence $fence -FenceLength $fenceLength -StripContainers $fenceStripContainers) {
                $fence = [char]0
                $fenceLength = 0
                $fenceStripContainers = $false
            }
        } else {
            $opening = Get-ReadmeOpeningFence -Line $body
            if ($null -ne $opening) {
                $fence = [char]$opening.Character
                $fenceLength = [int]$opening.Length
                $fenceStripContainers = [bool]$opening.StripContainers
                Mask-ReadmeRange -Characters $characters -Start $offset -End ($offset + $line.Length)
            }
        }
        $offset += $line.Length + 1
    }

    # A comment marker inside a code span is code. A backtick inside an HTML
    # comment is comment text. The earlier opening construct wins, so neither
    # form can hide a later rendered badge.
    $masked = -join $characters
    $ranges = [System.Collections.Generic.List[object]]::new()
    $blockStart = 0
    $offset = 0
    $inBlockquote = $false
    foreach ($line in $masked -split "`n") {
        $lineStart = $offset
        $offset += $line.Length + 1
        $body = $line.TrimEnd("`r")
        if ([string]::IsNullOrWhiteSpace($body)) {
            Add-ReadmeCodeSpanRanges -Text $masked -Start $blockStart -End $lineStart -Ranges $ranges
            $blockStart = $offset
            $inBlockquote = $false
            continue
        }
        if ($body -match '^ {0,3}> ?') {
            $quoteBody = $body
            while ($quoteBody -match '^ {0,3}> ?') {
                $quoteBody = $quoteBody.Substring($Matches[0].Length)
            }
            if ($quoteBody -match '^ {0,3}#{1,6}(?:[ \t]|$)') {
                Add-ReadmeCodeSpanRanges -Text $masked -Start $blockStart -End $lineStart -Ranges $ranges
                Add-ReadmeCodeSpanRanges -Text $masked -Start $lineStart -End ($lineStart + $line.Length) -Ranges $ranges
                $blockStart = $offset
                $inBlockquote = $false
                continue
            }
            if (-not $inBlockquote) {
                Add-ReadmeCodeSpanRanges -Text $masked -Start $blockStart -End $lineStart -Ranges $ranges
                $blockStart = $lineStart
            }
            $inBlockquote = $true
            continue
        }
        if ($inBlockquote) {
            Add-ReadmeCodeSpanRanges -Text $masked -Start $blockStart -End $lineStart -Ranges $ranges
            $blockStart = $lineStart
            $inBlockquote = $false
        }
        if ($body -match '^ {0,3}#{1,6}(?:[ \t]|$)') {
            Add-ReadmeCodeSpanRanges -Text $masked -Start $blockStart -End $lineStart -Ranges $ranges
            Add-ReadmeCodeSpanRanges -Text $masked -Start $lineStart -End ($lineStart + $line.Length) -Ranges $ranges
            $blockStart = $offset
            continue
        }
        if ($body -match '^ {0,3}(?:(?:\*[ \t]*){3,}|(?:-[ \t]*){3,}|(?:_[ \t]*){3,})$') {
            Add-ReadmeCodeSpanRanges -Text $masked -Start $blockStart -End $lineStart -Ranges $ranges
            Add-ReadmeCodeSpanRanges -Text $masked -Start $lineStart -End ($lineStart + $line.Length) -Ranges $ranges
            $blockStart = $offset
            continue
        }
        if ($body -match '^ {0,3}(?:[-+*]|\d{1,9}[.)]) +') {
            Add-ReadmeCodeSpanRanges -Text $masked -Start $blockStart -End $lineStart -Ranges $ranges
            $blockStart = $lineStart
            continue
        }
    }
    Add-ReadmeCodeSpanRanges -Text $masked -Start $blockStart -End $masked.Length -Ranges $ranges
    $searchFrom = 0
    while ($true) {
        $start = $masked.IndexOf("<!--", $searchFrom, [System.StringComparison]::Ordinal)
        if ($start -lt 0) {
            break
        }
        $backslashes = 0
        $position = $start - 1
        while ($position -ge 0 -and $masked[$position] -eq '\') {
            $backslashes++
            $position--
        }
        if (($backslashes % 2) -eq 1) {
            $searchFrom = $start + 1
            continue
        }
        $end = $masked.IndexOf("-->", $start + 4, [System.StringComparison]::Ordinal)
        $stop = if ($end -lt 0) { $masked.Length } else { $end + 3 }
        [void]$ranges.Add([pscustomobject]@{
                Start = [int]$start
                End = [int]$stop
            })
        $searchFrom = $stop
    }

    $cursor = 0
    foreach ($range in @($ranges | Sort-Object -Property Start, End)) {
        if ($range.Start -lt $cursor) {
            continue
        }
        Mask-ReadmeRange -Characters $characters -Start $range.Start -End $range.End
        $cursor = $range.End
    }
    -join $characters
}

function Get-ReadmeBadgeViolations {
    param([Parameter(Mandatory = $true)][AllowEmptyString()][string]$Text)

    $violations = [System.Collections.Generic.List[string]]::new()
    $masked = Get-ReadmeMaskedText -Text $Text
    $lineNumber = 0
    foreach ($line in $masked -split "`r?`n") {
        $lineNumber++
        foreach ($match in [regex]::Matches($line, 'https://img\.shields\.io/[^''"\)\>\s]+')) {
            $url = $match.Value
            if ($url -notmatch '[?&]style=for-the-badge([&#]|$)') {
                [void]$violations.Add("README.md:${lineNumber}: $url")
            }
        }
    }

    if ($violations.Count -eq 0) {
        return
    }
    [string[]]$violations.ToArray()
}

function Test-ReadmeBadges {
    if ($null -ne $script:PreloadError) {
        Skip "README badge styles" "staged content preload failed"
        return
    }

    if ($script:StagedFiles -notcontains "README.md") {
        Skip "README badge styles" "README.md not staged"
        return
    }

    $readme = Get-PolicyText -Path "README.md"
    if ($null -eq $readme) {
        Skip "README badge styles" "README.md not present in index"
        return
    }

    $violations = @(Get-ReadmeBadgeViolations -Text $readme)
    if ($violations.Count -gt 0) {
        Fail "README badge styles" "All Shields.io badges must use style=for-the-badge.`n$($violations -join "`n")"
    } else {
        Pass "README badge styles"
    }
}

if ($SourceOnly) {
    . (Join-Path $PSScriptRoot "pre-commit-rust.ps1")
    $script:RustPanicPolicyLoaded = $true
    return
}

function Complete-PreCommit {
    # Drain any discovery process the run never consumed (an early failure can
    # skip Get-WorktreeChangedFiles / the rust-diff wait) so nothing is orphaned.
    Remove-PreCommitPendingGit
    $script:PreCommitTimer.Stop()
    Write-Host "[pre-commit] Completed in $($script:PreCommitTimer.ElapsedMilliseconds)ms"

    if ($script:PreCommitTimer.ElapsedMilliseconds -gt $script:HookBudgetMs) {
        $slowestChecks = @($script:CheckTimings |
                Sort-Object -Property ElapsedMilliseconds -Descending |
                Select-Object -First 3)
        if ($slowestChecks.Count -gt 0) {
            $summary = @($slowestChecks | ForEach-Object { "$($_.Name)=$($_.ElapsedMilliseconds)ms" }) -join ", "
            Write-Host "[pre-commit] WARN: runtime $($script:PreCommitTimer.ElapsedMilliseconds)ms exceeded ${script:HookBudgetMs}ms target. Slowest checks: $summary"
        } else {
            Write-Host "[pre-commit] WARN: runtime $($script:PreCommitTimer.ElapsedMilliseconds)ms exceeded ${script:HookBudgetMs}ms target."
        }
        if ($EnforceBudget) {
            Fail "Hook runtime budget" "Runtime $($script:PreCommitTimer.ElapsedMilliseconds)ms exceeded ${script:HookBudgetMs}ms target."
        }
    }

    if ($script:Failed -gt 0) {
        Write-Host "[pre-commit] $script:Failed failed, $script:Passed passed, $script:Skipped skipped."
        Write-Host "[pre-commit] Slow semantic checks stay outside git hooks. Run:"
        Write-Host "  cargo fmt --check"
        Write-Host "  cargo clippy --locked --all-targets --all-features -- -D warnings"
        Write-Host "  cargo test --locked --all-features"
        Write-Host "  ./scripts/run-local-ci.sh"
        exit 1
    }

    Write-Host "[pre-commit] All checks passed ($script:Passed passed, $script:Skipped skipped)."
    exit 0
}

$changedFilesTimer = if ($script:InspectWorktree) {
    $script:WorktreeDiscoveryTimer
} else {
    [System.Diagnostics.Stopwatch]::StartNew()
}
try {
    if ($script:InspectWorktree) { Initialize-WorktreeRustChangelog }
    $allChangedFiles = [string[]]@(if ($script:InspectWorktree) {
            Get-WorktreeChangedFiles -Pathspecs $script:WorktreePolicyPathspecs
        } else {
            Get-StagedFiles
        })
    $changedFilesTimer.Stop()
    $changedProductionRustFiles = [string[]]@($allChangedFiles | Where-Object { Test-ProductionRustSourcePath -Path $_ })
    if ($changedProductionRustFiles.Count -gt 0 -and
        ($script:InspectWorktree -or $allChangedFiles -ccontains ".github/internal-refactor.json")) {
        # A modified test-only file cannot change another file's panic context.
        # Keep all source paths for structural changes so Git sees both sides
        # of renames and copies, including moves between test and runtime files.
        $changedSourcePaths = $changedProductionRustFiles
        if ($script:InspectWorktree -and $script:WorktreeHasStructuralChanges) {
            $changedSourcePaths = @($allChangedFiles | Where-Object {
                $_ -ceq 'src' -or $_.StartsWith('src/', [System.StringComparison]::Ordinal)
            })
        }
        # Keep capacity for Git options and native argument quoting on Windows.
        if (($changedSourcePaths -join ' ').Length -gt 4096) {
            $changedSourcePaths = @('src')
        }
        # Staged refactor validation can overlap this source-only read.
        # Doc version sync can re-stage version docs, and it never writes src.
        $script:PendingRustPanicDiff = Start-PendingGit -GitArguments (Get-RustPanicDiffArguments -Pathspecs $changedSourcePaths)
    }
} catch {
    # A discovery-stage throw aborts before Complete-PreCommit's sweep can run.
    # Get-WorktreeChangedFiles already drained the status/untracked pair, so
    # drain the remaining diff and content read before failing the hook.
    $discoveryError = $_
    try { Remove-PreCommitPendingGit } catch { }
    throw $discoveryError
}
Write-Profile -Name "Changed file discovery" -ElapsedMilliseconds $changedFilesTimer.ElapsedMilliseconds
[void]$script:CheckTimings.Add([pscustomobject]@{
        Name = "Changed file discovery"
        ElapsedMilliseconds = [long]$changedFilesTimer.ElapsedMilliseconds
    })
$script:HookPolicyChangedFiles = [string[]]@($allChangedFiles | Where-Object { $script:HookPolicyFiles -contains $_ })
$script:StagedFiles = $allChangedFiles
# Only these checks can use worktree text after proving it equals the index.
# Ordinary Rust classification reads exact blobs, so it needs no filesystem comparison.
$worktreeTextRelevant = @($allChangedFiles | Where-Object {
        $script:HookPolicyFiles -contains $_ -or
        $script:SkillsIndexToolingFiles -contains $_ -or
        ($_.StartsWith(".llm/") -and $_.EndsWith(".md"))
    }).Count -gt 0
if ((-not $script:InspectWorktree) -and $worktreeTextRelevant) {
    $script:UseWorktreeTextForStagedFiles = Test-WorktreeMatchesIndexForPaths -Paths $allChangedFiles
}

if ($script:InspectWorktree) {
    Write-Step "Running fast worktree preflight checks..."
} else {
    Write-Step "Running fast last-resort checks..."
}

if ($script:InspectWorktree) {
    if (-not (Invoke-Check "Worktree/index policy consistency" { Test-WorktreeIndexPolicyConsistency })) { Complete-PreCommit }
}

# Keep the crate version and the docs that quote it in lockstep for every
# commit shape (runs before the Rust early-exit below so a Cargo.toml bump that
# also touches Rust still auto-syncs).
if (-not (Invoke-Check "Doc version sync" { Repair-DocVersionsIfNeeded -ChangedFiles $allChangedFiles })) { Complete-PreCommit }

# Mirror the hosted changelog gate at commit time (issue #700): a non-internal
# change without a CHANGELOG.md update must fail here, not in hosted CI.
if (-not (Invoke-Check "Changelog gate" { Test-ChangelogGate -ChangedFiles (Get-ChangelogGateChangedFiles) })) { Complete-PreCommit }

# [Unreleased] entries stay user-visible (issue #722): no Tests:/CI: release notes.
if (-not (Invoke-Check "Changelog content" { Test-ChangelogContentVisibility })) { Complete-PreCommit }

if (-not (Invoke-Check "Hook speed policy" { Test-FastHookSource })) { Complete-PreCommit }
if ($changedProductionRustFiles.Count -eq 0) {
    if (-not (Invoke-Check "Rust panic patterns" { Skip "Rust panic patterns" "no production Rust files staged" })) { Complete-PreCommit }
} elseif (-not (Test-RustPanicPolicyRelevantDiff -Pathspecs $changedProductionRustFiles)) {
    if (-not (Invoke-Check "Rust panic patterns" { Pass "Rust panic patterns" })) { Complete-PreCommit }
} else {
    if (-not (Invoke-Check "Rust panic patterns" {
                if (-not $script:RustPanicPolicyLoaded) {
                    . (Join-Path $PSScriptRoot "pre-commit-rust.ps1")
                    $script:RustPanicPolicyLoaded = $true
                }
                Test-RustAddedPanicPatterns
            })) { Complete-PreCommit }
}

$metadataPolicyTriggered = @($allChangedFiles | Where-Object {
        $script:SkillsIndexToolingFiles -contains $_ -or
        ($_.StartsWith(".llm/") -and $_.EndsWith(".md")) -or
        $_ -eq "README.md"
    }).Count -gt 0
if (-not $metadataPolicyTriggered) {
    Complete-PreCommit
}

Add-StagedContentPreload
if ($null -ne $script:PreloadError) {
    Fail "Staged content preload" $script:PreloadError
    Complete-PreCommit
}

if (-not (Invoke-Check "Skills index freshness" { Repair-SkillsIndexIfNeeded })) { Complete-PreCommit }
if (-not (Invoke-Check "LLM file sizes" { Test-LlmFileSizes })) { Complete-PreCommit }
if (-not (Invoke-Check "README badge styles" { Test-ReadmeBadges })) { Complete-PreCommit }

Complete-PreCommit
