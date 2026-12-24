# Troubleshooting

Start with `depsmith init`: it checks the native tools your targets use and
offers to install the missing ones. `depsmith doctor` shows every native tool
(Pixi, uv, cargo, conda-lock and its solver, npm, Grype), where it was found, which
versions have been tested, and what each adapter supports.

| Message or symptom | Cause and fix |
|---|---|
| Exit 2, "not supported by the … adapter" / "cannot be enforced by the … adapter" | The requested option is unsupported for that target. Remove it, or follow the hint. `--cooldown-days` is rejected rather than ignored; use Pixi's `exclude-newer`. Other options that do not apply to a target (for example `--install` on a workflow) are only noted under validation. |
| Exit 2, "not a direct dependency of any selected target" | `--package`/`--accept` names must be declared directly by a selected target. Check spelling; conda names are case-insensitive but distinguish `-` and `_`. |
| "proposal is stale" | The repository changed after preparing (files, tags or the index). Prepare again. |
| "another depsmith operation is in progress in this repository" | Another apply or recover holds `.depsmith/lock`. Wait for it; the lock is released automatically if that process died. |
| "no pixi.lock to scan" | `scan` needs an existing lock. Create it with `pixi lock` or `depsmith update`. |
| "The workspace does not support '<platform>' on this machine" | Editable or source PyPI packages are built for the machine running the update; add its platform to Pixi's `platforms`. |
| "the selected root is inside a Git repository" | Select the repository root, not a subdirectory. |
| Git layout rejected (sparse checkout, includes, worktree-specific configuration, …) | These layouts cannot be staged reproducibly yet. |
| "the target's directory holds paths left out of the stage" | The target's directory holds a symlink pointing outside the repository (or into another left-out path), a nested repository or a submodule, which the stage does not copy. Targets elsewhere in the repository are unaffected; see [Reviewing and applying](Reviewing-and-applying). |
| "local dependency escapes the repository" | Local path dependencies must be inside the repository. |
| "local path unavailable in stage" | A local dependency path is missing from the stage: it does not exist, or it is ignored and untracked. Commit it or remove the dependency. |
| A backend "not found", or `init` exits 3 | The tool is not installed. Run `depsmith init` (or `init --fetch-tools` in CI) to install the tested release, install it yourself, or pass `--tool NAME=PATH`. cargo comes with a pinned rustup toolchain and conda-lock is installed with uv (offered first when missing). |
| Validation note "… changed since depsmith installed it" or "… now uses …" | A tool `init` installed was modified, or depsmith now pins another version. It is not used; run `depsmith init` to install it again. |
| Exit 3 with a backend's error | The last 40 stderr lines are shown with credentials redacted, under the backend's error line when they hold none. Timeouts: raise `--timeout-seconds`. |
| Exit 5 | Some targets failed; others can be applied with `--allow-partial`. |
| An apply was interrupted | Run `depsmith recover --root PATH`. |
| "error sending request" behind a company proxy | A proxy that inspects TLS signs with its own certificate authority. depsmith trusts the system certificate store besides its bundled roots: install the authority there, or name a PEM file in `SSL_CERT_FILE`. "cannot construct HTTP client" means that store or file holds no valid certificate. |
| Suggestion "not established" | The availability lookup failed (network, authenticated or non-JSON index, unrecognised `exclude-newer`). The suggestion is kept, not dropped. |
| Package listed as unassessed | No verifiable identity; add a reviewed identity mapping if appropriate. Unassessed is never clean. |
