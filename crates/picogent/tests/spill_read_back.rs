//! What the model was told it saved, it can read back.
//!
//! The spill policy is the engine's; the `read` tool is the toolbox's. The
//! test needs both, and the crate that has both is the product.

use picogent_engine::tool::Tool;
use picogent_tools::tool::read::ReadTool;
use picogent_tools::tool::write::WriteTool;

#[tokio::test]
async fn the_model_can_read_back_what_it_was_told_it_saved() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = picogent_engine::tool::ToolContext {
        identity: std::sync::Arc::new(picogent_engine::identity::Identity::anonymous()),
        session_id: "ses_1".into(),
        message_id: "msg_1".into(),
        call_id: "call_1".into(),
        agent: picogent_engine::agent::Agent::fallback(),
        cwd: dir.path().to_path_buf(),
        workspace_root: dir.path().to_path_buf(),
        bus: picogent_engine::bus::Bus::new(4),
        permissions: None,
        subagent: None,
        interaction: None,
        interrupt: None,
        shell: None,
    };

    let body = "needle\n".repeat(20_000);
    let full = body.len();
    let spilled =
        picogent_engine::spill::bounded(dir.path(), &body, 30_000, &ctx.session_id, &ctx.call_id);
    let mut sent = spilled.text.clone();
    if let Some(note) = spilled.note() {
        sent.push_str(&note);
    }
    assert!(sent.len() < 31_000, "the bound was not applied: {}", sent.len());
    assert!(sent.contains("needle"), "the head was lost");

    let path = spilled.path.clone().expect("the rest must be kept somewhere");
    assert!(sent.contains(&path.display().to_string()), "the model was not told where");

    // And the call the note names actually works, through the real reader.
    //
    // `read` pages — 2000 lines a page — so "the round trip works" does not
    // mean one call returns the lot. It means the model can walk the whole
    // thing, which is the property that was missing before: output that used
    // to be dropped had no walk at all. So this follows the offsets rather
    // than asserting a single call, because a single call succeeding is also
    // what a truncated-and-discarded file looks like.
    let mut collected = String::new();
    let mut offset: Option<usize> = None;
    for _ in 0..64 {
        let path_text = path.display().to_string();
        let mut input = serde_json::json!({ "path": path_text });
        if let Some(offset) = offset {
            input["offset"] = serde_json::json!(offset);
        }
        let page = ReadTool
            .execute(&ctx, input)
            .await
            .expect("the model must be able to read back what it was told about");
        assert!(page.text.contains("needle"), "a page came back with none of it");
        collected.push_str(&page.text);
        // The marker names the next line, which is what makes the walk
        // possible without the model having to guess an offset.
        let Some(next) = next_offset(&page.text) else {
            break;
        };
        offset = Some(next);
    }
    assert!(collected.len() >= full, "paging reached {} of {full} bytes", collected.len());
    assert!(collected.contains("needle\n"), "the file came back mangled rather than short");
}

#[test]
fn the_exemption_does_not_extend_to_writing() {
    assert_eq!(ReadTool.permission_action(), "read");
    assert_ne!(
        WriteTool::new(Default::default()).permission_action(),
        "read",
        "if writes claimed the read action, `is_readable_spill` would exempt them too"
    );
}

/// The offset `read` says to continue from, or `None` when the page was the
/// last one.
///
/// Parsed out of the reader's own marker rather than recomputed here: a test
/// that recomputes it would pass against a reader whose marker had moved on
/// without the paging following, which is the bug worth catching.
fn next_offset(page: &str) -> Option<usize> {
    let marker = page.rfind("use offset=")?;
    let rest = &page[marker + "use offset=".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}
