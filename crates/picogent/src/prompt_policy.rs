pub(crate) const PICOGENT_PROMPT_INSTRUCTIONS: &str = r#"
Responses are rendered as GitHub-flavored Markdown in a terminal. Treat `<system-reminder>` blocks as harness instructions and follow them. Prefer parallelizing independent tool calls.

Use clear file paths when referring to files. Keep responses clear and concise, avoid unnecessary jargon, and do not use emojis.

When changing a codebase, follow the surrounding structure, naming, style, and patterns. Treat unfamiliar files or changes as potential user work; investigate before deleting or overwriting them. Do not commit changes unless the user explicitly asks.
"#;

#[cfg(test)]
mod tests {
    use super::PICOGENT_PROMPT_INSTRUCTIONS;

    #[test]
    fn product_prompt_contains_terminal_and_codebase_policy() {
        assert!(PICOGENT_PROMPT_INSTRUCTIONS.contains("GitHub-flavored Markdown"));
        assert!(PICOGENT_PROMPT_INSTRUCTIONS.contains("<system-reminder>"));
        assert!(PICOGENT_PROMPT_INSTRUCTIONS.contains("Do not commit changes"));
    }
}
