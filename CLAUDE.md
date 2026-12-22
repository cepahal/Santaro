# Santaro

- **No comments.** Not in source, config, scripts or workflows, and no doc
  comments. `cargo test` fails on any (`tests/no_comments.rs`). Say it with names
  and tests; anything longer goes in `docs/`.
- Text a model reads from a type's schema is `#[schemars(description = "...")]`,
  and a tool's is `#[tool(description = "...")]`.
