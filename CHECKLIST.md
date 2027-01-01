# Helix Project Checklist

What is in place, and what is still open.

## Done
- [x] MIT license, code of conduct, contribution guide, governance, changelog and roadmap.
- [x] CI on Linux, macOS and Windows: formatting, clippy, tests, `cargo audit`, installer and Docker image.
- [x] End-to-end tests with a scripted model on all three systems, and tests of the interactive terminal on Linux and macOS.
- [x] Releases are published only after all tests pass, with a signed record of where they were built.
- [x] Releases with binaries, SHA-256 checksums and a Docker image on the GitHub Container Registry.
- [x] Crate documentation on GitHub Pages.
- [x] Evals with hidden checks (`evals/`), run by hand.
- [x] Dependabot for version updates.

## Open
- [ ] Independent security audit.
- [ ] Eval results with real models, published for each release.
- [ ] Automated tests of the interactive terminal on Windows.
- [ ] Publishing on crates.io (the name `helix` is taken by another project).
- [ ] Recording of a short session for the README.
- [ ] GitHub Discussions.
