Journeys spawn the executables named by PLUGIN_BIN and PROVIDER_BIN, the released core CLI,
real git and real onevcs; only GitHub's HTTP boundary (tests/support/boundary.py) is doubled.
Provider journeys reach it through the real `gh` (`GH_HOST=github.localhost`, `HTTP_PROXY`).
`tests/fixtures/recorded/` holds a real public artifact; never hand-edit it. Assert posted
bodies, saved files and the requests the boundary saw. The installed-artifact job reruns these
same suites from outside the checkout rather than maintaining a second contract.
