# Wiredusk local workflow

Follow [AGENTS.md](AGENTS.md) for product boundaries, testing, and Git rules.

- Use `/Users/ftontaro/Desktop/Wiredusk` for all edits, tests, builds, and local commits.
  Work directly on local `main`. Create another branch, clone, worktree, or checkout only
  if the owner explicitly asks for one.
- Preserve unrelated staged and working-tree changes. Commit only task changes on local `main`.
- Run `cargo xtask package` from the Wiredusk root. The macOS bundle is `dist/Wiredusk.app`.
- Push, open or update a PR, and publish only when the owner explicitly asks.
  Use `wiredusk-delivery` only for requested PR delivery.
