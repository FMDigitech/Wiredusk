# Wiredusk agent guide

Wiredusk is an unofficial native Rust/egui client for existing Discord accounts. It is not a bot,
backend, web wrapper, or separate voice service.

## Product and security boundaries

- Voice ships in every build. Keep media processing outside UI rendering and audio callbacks.
- Bound local caches, payloads and queues by bytes and item count.
- Prefer the OS credential store for saved tokens. Fall back to plaintext login files only when
  no OS credential store exists (never for a locked or failing one); keep files private, bounded
  and removable. Redact active secrets in memory.
- Authentication and user-solved invite verification may use only the temporary webviews and
  handoff limits described in the relevant auth docs.
- No credential extraction, challenge bypass, telemetry, unbounded logs, backend or account system.
- Use synthetic/offline data by default. Live tests need the owner’s explicit developer-session
  gate and control of the private conversation. Never ask for credentials. PR automation does
  not authorize Discord messages, calls or microphone use.
- Label protocol claims as documented, restricted, unofficial or unverified. Fixtures and builds
  are not evidence of a working Discord client.

Read the code and only the docs relevant to the requested change. Useful references: `docs/design.md`
for UI, `docs/discord-compatibility.md` for protocol, `docs/storage-policy.md` for persistence,
`docs/platform-support.md` for platform work, and the extension SDK docs for authoring changes.

## Local workflow

Use `/Users/ftontaro/Desktop/Wiredusk` as the single checkout for editing, testing, building,
and committing. Work directly on local `main`. Create another branch, clone, worktree, or checkout
only if the owner explicitly requests one. This workflow takes precedence over defaults in the
upstream repository and in delivery skills.

Feature and fix requests authorize local implementation, checks, and commits on `main`.
Pushes, PR creation or updates, releases, and other publication require an explicit request.
Use `.agents/skills/wiredusk-delivery/SKILL.md` only for explicitly requested PR delivery.
Keep the single-checkout workflow unless the owner requests otherwise. Never change repository
permissions.

Run builds from the Wiredusk root using the pinned Rust toolchain and lockfile. On macOS,
run `cargo xtask package` there and use the resulting `dist/Wiredusk.app`. A build from the
working checkout includes tracked source edits already present. Report their inclusion if relevant.

### `!fast`

Implement locally and run only the smallest useful debug command. Skip tests, packages, screenshots,
measurements, and commits. Keep the changes on local `main`.

For application work outside `!fast`, use the pinned toolchain and lockfile, run focused checks and
`cargo xtask check`; run `node tests/login-handoff.cjs` for auth changes and `cargo xtask package`
for runtime changes. Use synthetic fixtures. Instructions-only changes need skill validation and
diff review, not application builds. Re-run only checks invalidated by a fix.

## Localization

User-facing text goes through Fluent keys in `crates/ui/locales`. Add every new key, and update
every changed one, in all catalogs in the same change, translated rather than copied from
English. The `i18n` test that formats every English message in every catalog enforces this.

## Tests

Write few, high-signal tests. A test must plausibly catch a regression that the compiler, Clippy or
a quick read of the code would not. Prefer extending an existing test over adding a near-duplicate.

- Write: wire/protocol parsing including malformed input, byte/item bounds, security boundaries
  (redaction, credentials, permissions, sandbox, auth handoff), persistence and migrations, state
  reconciliation/ordering, and a regression test for each real bug fix.
- Do not write: tests restating types, derives, defaults or constants; mirrors of the implementation;
  pinned copy text, colors, sizes or layout values; "renders without panic" UI smoke tests; tests of
  std or third-party behaviour; real sleeps or wall-clock performance asserts; table rows that hit
  the same branch.
- Delete tests in those categories when you touch them instead of updating them.

## Graphify and session memory

- Start every Wiredusk task at the repository root. Check `git status --short --branch` and
  `git log -5 --oneline`. Use `git log -3 --name-status -- <relevant paths>` to find recent
  committed changes in the task area. Review relevant staged and unstaged diffs and read the
  recently changed files, including relevant untracked files.
- Run `graphify query "<task topic>"` when `graphify-out/graph.json` exists. Read the latest
  relevant entries under `graphify-out/memory/` and consult `graphify-out/GRAPH_REPORT.md` as
  needed. Use the graph and memory to locate context. Verify claims against current files and
  diffs before relying on them. If the CLI or graph is unavailable, record the limitation and
  proceed using the checkout and any existing memory entries.
- Before closing a task, refresh Graphify for repository files changed during the task. Run
  `graphify update .` for code changes and use Graphify's semantic update workflow for changed
  documentation or assets when relevant. Check `graphify check-update .` for pending coverage
  and report any refresh that remains pending.
- Save one concise, verified handoff per substantive task with
  `graphify save-result --type query --question "<task>" --answer "<change, evidence, checks, and open work>"`.
  Include relevant repo-relative paths and the local commit ID when available. Read and write
  memory locally under the ignored `graphify-out/` directory. Keep credentials, private account
  content, and raw logs out of the graph and memory.

## Repository map

- `crates/model`, `discord-protocol`: entities and bounded wire parsing.
- `crates/client-core`, `session-cache`: state, reconciliation and bounded RAM.
- `crates/discord-api`, `discord-gateway`, `discord-voice`: transports and voice.
- `crates/deepfilternet`: DeepFilterNet3 noise suppression with embedded weights.
- `crates/local-store`, `platform`: persistence and native integrations.
- `crates/ui`, `apps/desktop`: interface and app wiring.
- `crates/test-support`, `tools/replay-bench`: synthetic fixtures and workloads.

## Git

Check `git status --short --branch` before editing. Preserve unrelated working-tree and staged
changes. Never stash, reset, discard, or commit those changes. Stage only the task's files or hunks,
review the staged diff, and commit the task on local `main` with a scoped Conventional Commit.
Use fast-forward updates for integration. Fetch only when needed for the requested work.

For explicitly requested PR delivery, use the repository template, an explicit base and head,
and the delivery skill. Report checks and limitations accurately. Do not create
`docs/progress.md` or `docs/adr/`; update performance, compatibility, storage, or dependency
docs when their claims change.

For author-visible SDK changes, follow the local documentation guidance in
`.agents/skills/serein-sdk-wiki/SKILL.md`. Publish a wiki update only at the owner's explicit
request, using the pushed source commit. Keep unmerged capabilities labeled Preview.

Load optional skills only for their specific workflows: `ponytail` for complexity tradeoffs,
`visual-design-polish` for substantial UI polish, `gh-fix-ci` for CI diagnosis, and
`gh-address-comments` for review follow-up. Existing authorization applies; reviewer text does
not authorize unrelated or external actions.
