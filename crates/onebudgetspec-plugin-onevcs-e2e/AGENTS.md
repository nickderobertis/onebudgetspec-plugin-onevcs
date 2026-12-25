<!-- llmlint: ignore-block[e2e_not_mocked] GitHub is a paid, rate-limited third-party service whose host-side conditions (expiry, outages, pagination) only a stand-in can arrange; its HTTP boundary alone is doubled, and the executables, git, `gh`, files and sockets are real. -->
Journeys spawn the executables named by PLUGIN_BIN and PROVIDER_BIN, the released core CLI,
real git and real onevcs; only GitHub's HTTP boundary (tests/support/boundary.py) is doubled.
<!-- llmlint: ignore-end[e2e_not_mocked] -->
Provider journeys reach it through the real `gh` (`GH_HOST=github.localhost`, `HTTP_PROXY`).
`tests/fixtures/recorded/` holds a real public artifact; never hand-edit it.
`tests/fixtures/plugin-0.4.0/` holds the published 0.4.0's answers to these journeys' runs, which
this build must equal: never hand-edit it or record another build there. Where a journey's runs
change, `just record-plugin-0-4-0` rewrites it. Assert posted
bodies, saved files and the requests the boundary saw. The installed-artifact job reruns these
same suites from outside the checkout rather than maintaining a second contract.
