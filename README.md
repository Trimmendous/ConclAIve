# ConclAIve

## Summary

ConclAIve is a Tauri desktop app that convenes fictional specialist agents to critique an idea, review a codebase, or debate a decision. Each member has a distinct voice, expertise, interruption style, and three-state animated portrait: stoic, talking, and angry.

![ConclAIve debate showing three personas and live interruptions](assets/conclaive-demo.gif)

T
## Requirements

- Rust stable with Cargo
- Tauri CLI v2 (`cargo install tauri-cli --version "^2.0" --locked`)
- The platform prerequisites for Tauri v2, including its system webview
- At least one supported AI harness, installed and signed in:
  - Codex CLI, available as `codex`
  - OpenCode, available as `opencode`
  - Claude Code, available as `claude`
  - Gemini CLI, available as `gemini`
  - GitHub Copilot CLI, available as `copilot`
  - Antigravity CLI, available as `agy`
  - Ollama, available as `ollama`, with its server running and at least one model pulled (turns are sent to the server with `curl`)
- Node.js for the deterministic test suite

## Build

```bash
cd src-tauri
cargo tauri build
```

For a development build with hot reload:

```bash
cd src-tauri
cargo tauri dev
```

## Short guide

1. Open **Settings**, choose Codex, OpenCode, Claude Code, Gemini CLI, GitHub Copilot, Antigravity, or Ollama, and enter a model id understood by that CLI. For Ollama, the models you have pulled are listed first.
2. Enter a question or decision in the prompt box.
3. Use **Suggest** or select council members manually.
4. Choose **Debate** for a shared argument or **Solo critique** for independent reviews.
5. Optionally set a codebase directory in Settings for read-only file analysis. Ollama models have no tools, so they discuss without reading the files.
6. Click **Convene**, then switch between **Tiles** and **Transcript** as the discussion runs.
7. Click a member to choose that persona's harness and corresponding model, or customize their voice, color, and portrait.

To preview the interface without invoking an AI harness, serve `dist/` with any static server and open `index.html?mock=1`.

Run the deterministic tests with:

```bash
node test/dynamics.test.js
node test/matching.test.js
node test/harness.test.js
node test/verdict.test.js
node test/resources.test.js
```

To check the harness adapters against the real CLIs (two short turns each, which spends a few tokens), name the harnesses and models to try:

```bash
cd src-tauri
CONCLAIVE_LIVE=gemini=auto,copilot=auto,antigravity=gemini-3.8-flash-low,ollama=llama3.2 \
  cargo test live_ -- --ignored --nocapture
```

## Future

- [ ] Add portrait preloading and compressed production formats
- [ ] Add user-selectable expression packs for custom personas
- [ ] Add session export and import
- [ ] Add configurable council presets
- [ ] Add end-to-end UI coverage
- [ ] Bundle signed installers for major desktop platforms

## Licensing

ConclAIve is available under the [MIT License](LICENSE).

## Contributing

Contributions from anyone are welcome. Open an issue for substantial changes, keep persona designs fictional, run all test files, and include a concise description of the behavior you changed.
