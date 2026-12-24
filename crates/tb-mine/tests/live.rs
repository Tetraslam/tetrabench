use std::{
    path::Path,
    time::{Duration, Instant},
};
use tb_mine::{MineScanFilter, inspect_session, scan_sessions};

#[test]
fn live_opencode() -> anyhow::Result<()> {
    let path = Path::new("/home/tetraslam/.local/share/opencode/opencode.db");
    if !path.is_file() {
        return Ok(());
    }
    let start = Instant::now();
    let roots = scan_sessions(
        path,
        &MineScanFilter {
            limit: Some(1024),
            ..Default::default()
        },
    )?;
    let elapsed = start.elapsed();
    eprintln!("{} candidates in {elapsed:?}", roots.len());
    assert!(
        elapsed < Duration::from_millis(500),
        "scan took {elapsed:?}"
    );
    // Avoid parsing a multi-day transcript just to smoke-test the live schema.
    let root = roots
        .iter()
        .min_by_key(|s| (s.duration_ms == 0, s.duration_ms))
        .expect("no sessions");
    let detail = inspect_session(path, &root.session_id)?;
    assert!(detail.session.session_id == root.session_id);
    assert!(detail.draft_preview.is_some());
    Ok(())
}
