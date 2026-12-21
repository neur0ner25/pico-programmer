# Localizations

All `*.toml` files in this directory are automatically discovered and embedded into the binary by `build.rs`.

## Adding a new language

1. Copy `en.toml` to `<code>.toml` (for example `de.toml`, `fr.toml`, `zh-cn.toml`).
2. Update `[meta]` with the language code and native display name:
   ```toml
   [meta]
   code = "de"
   name = "Deutsch"
   ```
3. Translate all string values, keeping `{placeholder}` tokens intact (for example `{chip}`, `{voltage}`).
4. Run `cargo test` to verify that every key matches `en.toml` and rebuild with `cargo build --release`.

No Rust source changes are needed — the new language will automatically appear in the GUI language selector and `--lang`.

If a key is missing in a translation, the application falls back to English (`en.toml`).
