# template-engine

Run from the target directory, with or without Git. Set `ENGINE_FLAKE` to a local checkout or a pinned flake reference. The examples below use `template-engine` for the installed binary; equivalently use `nix run "$ENGINE_FLAKE" -- COMMAND`.

```sh
template-engine update                 # explicitly resolve external sources and write lock.json
template-engine fetch                  # on another machine: populate cache from committed pins
template-engine check                  # 0 clean, 1 drift, 2 error
template-engine plan                   # use plan --init for first adoption only
template-engine apply --expect REVIEW_ID
template-engine check
```

Only `update` and `fetch` contact Git remotes for source resolution. Nix may need network access to acquire the engine itself. In CI use `fetch` for external sources, then `check`, **not** `update` or `apply`. A project using only `self` needs neither a lock nor a fetch step. See [this project's manifest](.template-engine/manifest.json), [exports](.template-engine/exports.json) and [generated workflow](.github/workflows/check.yml).

## Private inputs

Only `plan` prints paths, diffs, provenance or detailed errors. Run it privately. Other commands emit summaries and suppress Git and age stderr. This does not protect against a compromised runner, shell tracing, external debug logging or untrusted code. Run the same `fetch` and `check` in a trusted checkout and workflow. Never provide private credentials to contributor-controlled jobs or unreviewed sources. Scope Git access externally. A warm cache permits offline checks without fresh Git authentication.

Plain JSON is sufficient when its readers may see the dependencies and ownership. To hide those details, encrypt the **consumer metadata** with age. For first adoption, feed the manifest directly from a trusted source, outside the project:

```sh
export TEMPLATE_ENGINE_IDENTITY=/absolute/private/identity
export TEMPLATE_ENGINE_RECIPIENTS=/absolute/trusted/recipients
export XDG_CACHE_HOME=/absolute/private/cache
mkdir -p .template-engine "$XDG_CACHE_HOME"
age -R "$TEMPLATE_ENGINE_RECIPIENTS" -o .template-engine/manifest.json.age /absolute/private/manifest.json
template-engine update
template-engine plan --init
```

Use the same commands as above. Supply a repeatedly readable age identity through protected runtime storage, not a key in the checkout. Writes also need a trusted recipient list including that identity. The engine verifies decryption before installing new ciphertext. It keeps lock, state and recovery journal as separate `.json.age` files, never stages their plaintext, rejects mixed modes and leaves unchanged files alone. Commit the encrypted manifest, lock and state, **never** the journal. For an existing project, finish any pending apply and encrypt all existing consumer metadata together outside the public tree. Changing recipients requires explicitly re-encrypting existing files; it cannot revoke old copies.

Exports, source payloads and rendered outputs are **not encrypted by this option**. Review anything intended for publication. Use a protected workspace for private outputs. Git caches contain plaintext objects: use a dedicated private cache outside the checkout, preferably temporary storage cleared after the job. Keep credentials, private caches, diffs and decrypted data out of Nix inputs, logs and artifacts. Encryption does not hide file sizes, existence or history.

## Consumer: `.template-engine/manifest.json`

```json
{
  "schema": 2,
  "sources": {
    "team": {"git": "ssh://git@forge.example.org/team/tools.git", "ref": "refs/heads/main"},
    "local": {"path": "../other-project"}
  },
  "imports": ["team:rust", "local:extras", "self:notes"],
  "exclude": ["client/", "local.env"]
}
```

Source aliases are local names, not permissions. The manifest binds its own imports. Each provider binds **its modules'** external imports, extensions and replacements in the optional `sources` object of its export index, using the same syntax. This includes modules consumed through `self`. A module never inherits the consumer's private bindings. The engine does not evaluate a provider's maintenance manifest or lock.

The final consumer locks all reachable sources. Direct required bindings take precedence for naming; transitive keys look like `repository.actions`. Identical Git URL and selector (default `HEAD`) or canonical local directory share one source. Different selectors for the same URL fail even if they happen to point to the same commit. Spell the same remote consistently. Local paths are relative to the declaring repository. Git providers cannot import working directories, and remote Git providers cannot select local file URLs.

Use a project-relative source directory or an HTTPS, SSH or `file:///` Git URL. `ref` defaults to `HEAD`; full branch or tag refs and full 40-digit commit IDs are supported. Keep credentials outside URLs and manifests; use Git helpers or an SSH agent. A local path must also exist in CI; prefer Git for shared sources.

`update` resolves **all reachable** external inputs, including local paths. Review and commit `.template-engine/lock.json`: it records source declarations, Git commits and SHA-256 digests of the export index, selected modules and payloads. Updating a moving ref can advance it even when you only changed imports. `fetch` uses the pinned commit, not the current branch tip, and never rewrites the lock. Stale pins or a changed set of external files require `update`. Git objects live under `$XDG_CACHE_HOME/template-engine` or `$HOME/.cache/template-engine`. The current checkout is read directly, never pinned to itself.

## Formatting and validation

To use a project formatter, add `format` to the consumer manifest. For example, with `oxfmt` on `PATH`:

```json
{
  "schema": 2,
  "imports": ["self:settings"],
  "format": {
    "command": ["oxfmt", "--write", "--no-error-on-unmatched-pattern"],
    "inputs": [".editorconfig"]
  }
}
```

`plan`, `apply` and `check` render the active managed files in a temporary directory. The engine executes the argument array directly there, appending sorted `./relative` filenames. Use a pinned executable or a project script on `PATH` that edits those files in place. Optional `inputs` are extra project files needed by the formatter, not arguments. A managed input uses its candidate bytes during rendering. `update` runs separately, so any inputs needed to format a new lock must already exist. Without `format` there is no external formatting step.

The second pass must produce identical bytes. Missing or extra files, changed context files, edits outside owned regions and formatter failures stop the operation. Only the final bytes count for hashes, review and drift. New or changed plaintext lock/state JSON runs through the same command separately and must parse back to the same typed data. Equivalent existing metadata keeps its serialization; use the normal project formatter for existing style violations. Encrypted metadata is never passed to the formatter.

Trust the selected modules, commands and configuration as executable dependencies, including on `check`. The command inherits only `PATH`; use absolute search paths and deterministic offline tools with in-tree caches disabled. The scratch directory is not a sandbox. Keep private outputs on protected temporary storage and isolate generation from publishing credentials.

Run the project's normal lint task **and** `template-engine check` on the finished tree before accepting changes. For example, provide a formatter script via a pinned devenv shell and reuse the project's lint hooks in CI. Don't call those hooks or the engine recursively from the formatter. CI checks the committed tree without fixing it.

## Provider: `.template-engine/exports.json`

```json
{
  "schema": 1,
  "modules": {
    "rust": "bundles/rust",
    "editor": "formats/editor",
    "ci/github": "workflows/github"
  }
}
```

The manifest and export index are independent and optional. Only listed names are importable. Directories are repository-relative (`.` for the root). Export names are slash-separated segments. Segments, aliases, output IDs and slot names use ASCII letters, digits, hyphens and underscores.

Each exported directory contains `module.json`. A bundle such as `bundles/rust/module.json` can be just imports:

```json
{"schema": 2, "imports": ["self:editor", "self:ci/github"]}
```

A module can provide capabilities and opt into integrations. For example, a Rust bundle:

```json
{
  "schema": 2,
  "provides": ["rust"],
  "imports": [
    "self:toolchain",
    {"module": "self:ci/github", "when": ["github:actions"]}
  ]
}
```

Start with required imports. Activate optional imports when **all** listed capabilities are present; repeat until no new capabilities appear. An inactive branch is not fetched. Capabilities are labels, never grants. Render dependencies first in declaration order, once per resolved export. Active cycles fail. To extend another module, import it from the integration itself so its output is available first. A manifest can skip a conditional edge with `"omit": ["team:ci/github"]` (for the example under `team:rust`); unknown omissions and attempts to skip required imports fail. This differs from excluding an output path.

An atomic module such as `formats/editor/module.json` can be just outputs:

```json
{"schema": 2, "outputs": [{"id": "settings", "file": "editorconfig", "path": ".editorconfig"}]}
```

Modules may also provide both. `file` is relative to the module directory; `path` is relative to the consumer. Use separate files for sources and destinations. Symlinks, traversal, attempts to overwrite local inputs and outputs inside `.template-engine/` are rejected.

- Use exactly one of `path`, `extend`, `replace`. `path` owns a whole file unless `region` supplies `begin` and `end` unique whole-line markers in an existing file. Disjoint regions may share a file. There are no implicit deletions.
- Declare `"slots": ["jobs"]` on a text output containing `{{slot:jobs}}` once. Later `"extend": "team:ci/github:workflow#jobs"` payloads concatenate in declaration order without separators or recursive expansion. Empty slots disappear. `"replace": "team:editor:settings"` replaces the payload, keeping its destination. Combining replacement and extensions is an error.
- `exclude` takes exact files or directory prefixes ending in `/`. Skipped destinations are untouched; input digests still need to match.

## Ownership lifecycle

On first adoption, inspect `plan --init` and apply its `init-…` review ID. Commit `.template-engine/state.json` with the outputs. It records each whole file or marked region, contributor IDs and last synchronized SHA-256. It is not a cache: restore missing state from version control rather than initializing over a lost baseline. Neither `update` nor `fetch` advances ownership.

`check` reports drift for pending state changes even if the files already match. Removing an import, output or contribution requires a reviewed plan. Retiring a whole file proposes deletion; retiring a region clears only its body, keeping markers and hand-owned surroundings. Transfers at the same destination update ownership without deleting the file. Changed content losing ownership blocks cleanup unless it already matches the new owner. To keep a path as-is, explicitly exclude it and review the release. A missing export is a resolution error, not authorization to remove its outputs.

## Review and development

This checkout imports [repository](https://github.com/aguimbao/repository) in two ways. Native flake-parts modules supply development tools (`nix develop --impure`, then `check-rust`). The template manifest imports the common settings and Rust/Nix ignore patterns; run `template-engine fetch` before the first check. The former `rust` export now lives in that provider. The engine's own CI template stays here.

Devenv generates the committed [Dev Container](.devcontainer/devcontainer.json) for fresh clones. Startup enters the pinned flake before running `devenv test` (including `check-rust`); the image's standalone CLI expects a `devenv.nix`. For interactive use run `nix develop --impure --no-update-lock-file`.

Preview changes **before entering the shell**, since shell entry overwrites the file. CI compares the same native output without running shell hooks. Edit `devcontainer.settings` in the flake. After reviewing the diff, enter the shell to regenerate and commit the result. If retiring this output, remove the discovery file and its CI check together.

```sh
expected=$(nix build --no-update-lock-file --no-link --print-out-paths .#devcontainer)
diff -u .devcontainer/devcontainer.json "$expected"
```

`plan` shows paths, source locations, Git revisions and unified diffs or binary hashes. Review privately. IDs bind the directory, declaration, resolved inputs and managed file states. `apply` recomputes before writing, stages files, installs them individually and writes ownership last. Cooperating commands lock the project directory. Keep other writers out; use trusted declarations and caches. This is not a sandbox or an all-or-nothing transaction.

During installation `.template-engine/pending.json` records before/after hashes, not backups. Never commit it. An interrupted apply blocks checks and updates. Run `plan` again, review and apply the new ID. If inputs changed or touched files match neither snapshot, restore them first. This handles process interruptions, not disk loss.

Run `cargo test --locked` with Git and age on PATH, or `nix build`. The acceptance tests use disposable folders and a local Git remote. They include self-maintained CI, drift, cycle and collision rejection, and locked offline rendering. The 0.1 prototype's schema-1 `inputs` are not read by 0.2: export the old module directories by name, move to schema 2 manifests and modules, remove manual hashes, qualify output references with the export name and run `update` for external inputs. Keep the old binary with its old declarations for regression comparisons.
