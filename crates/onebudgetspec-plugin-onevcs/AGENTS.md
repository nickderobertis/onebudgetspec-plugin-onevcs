Budget semantics and wire types belong to onebudgetspec-core: import them, never restate
them. Version control and its host are reached only through onevcs's public API: start no
`git` or `gh` and name no host API address (repo-checks scans `src/`); add no HTTP client.
The `history` verb's flags are what the action invokes; `onebudgetspec-provider` speaks
core's provider protocol, whose shapes core declares.

`tests/fixtures/github-wire.json` is the one record of GitHub's answers, and both HTTP doubles
read it. Never hand-edit it: `just record-github-wire` rewrites it.

Declare a dependency whose types or trait impls appear in the public API in this crate's
own `Cargo.toml`, not by workspace inheritance: release-plz reads only commits touching this
directory, so that is how an adoption's `feat!`/`fix!` reaches the version bump.
