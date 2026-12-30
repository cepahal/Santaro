# Santaro

- **No comments.** Not in source, config, scripts or workflows, and no doc
  comments. `cargo test` fails on any (`tests/no_comments.rs`). Say it with names
  and tests; anything longer goes in `docs/`.
- **No hardcoded model names or versioned app paths** outside test modules.
  `cargo test` fails on either (`tests/no_pinned_names.rs`). Defaults live in
  `src/defaults.rs`; find apps at runtime.
- Text a model reads from a type's schema is `#[schemars(description = "...")]`,
  and a tool's is `#[tool(description = "...")]`.
