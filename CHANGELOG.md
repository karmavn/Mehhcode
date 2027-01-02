# Changelog

## Unreleased

- Reject unknown settings and model file keys at the root and in sandbox settings. Correct typos before starting or saving settings.
- Restrict session append permissions and report poisoned locks without printing their contents.
- Resolve Git outside the working directory. Isolate Poppler on Linux and macOS. Windows PDF extraction now requires a sandbox launcher.
- Centralize tool replacement and CLI meta-tool selection. Split shell parsing and session reload logic into separate modules.
- Replace chrono with time in the search engine, update yanked serde and pin-project-lite versions, and pin Rust 1.101.0.
- Reject malformed JSON tokens in long session records. Add randomized parser tests, property tests, policy mutation checks, benchmark verification and a three-platform draft release workflow with source and licensing materials.
