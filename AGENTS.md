# FFF.nvim guidance
FFF is a file finder, not a completion plugin.

## Invariants
- Keep public Rust, C, Lua and Bun APIs compatible.
- `fff-core::list_directory` / `fff_list_directory`: stateless, bounded-depth, one directory, ignore rules, no index; works at root and home (`lists_a_filesystem_root_and_a_home_directory`).

## Decide
- Index, score, watch or hot path -> Rust; Neovim integration or UI -> Lua.
- Lock -> avoid long mutex/RwLock guards.
- Public Lua -> type annotations and `vim.validate()`.
- JS API output -> regenerate; no hand edits.
- UI change -> preserve navigation, selection and preview; test `prompt_position="top"` and `"bottom"` (`picker_updates_spec.lua`). Large change -> executable Neovim test.
- Rust items -> prefer private. No module or file-header comments.

## Commands
- Iterate -> smallest relevant Make targets.
- Finish -> `make format`, `make lint`, `make test`, `make build`.
