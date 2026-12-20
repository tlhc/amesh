fn check_peer_handoff(backend: &str) {
    let mut sandbox = Sandbox::new();
    sandbox.start();
    let result = sandbox.json(
        &["hook", "session", "--backend", backend],
        Some(json!({"session_id": format!("handoff-{backend}"), "cwd": sandbox.root})),
    );
    let context = if matches!(backend, "pi" | "opencode") {
        &result["context"]
    } else {
        &result["hookSpecificOutput"]["additionalContext"]
    }
    .as_str()
    .unwrap();
    let missing: Vec<_> = [
        "Fan out work as one job per peer",
        "Same-circle by default; use cross_circle=true for a job, ask or notification to another circle",
        "including job asks from jobs you created",
        "amesh_job_create(assigned_peer=...) for work with its own acceptance criteria",
        "even for one worker with no dependencies",
        "amesh_ask() for questions, clarifications, decisions or status",
        "For a cross-circle job, name the target checkout and revision",
        "depends_on only for real prerequisites",
        "Workers ack the job's ask with the actual result",
        "The hub settles the job",
        "Coordinators take the result from the pushed ack",
        "a new job for a new independent deliverable",
        "Return the result, evidence, artifact paths and remaining limits",
        "Explicit user instructions take precedence",
        "amesh_list_peers(detail=true)",
    ]
    .into_iter()
    .filter(|clause| !context.contains(clause))
    .collect();
    assert!(
        missing.is_empty(),
        "{backend} missing {missing:?}: {context}"
    );
}

#[test]
fn peer_handoff_reaches_pi() {
    check_peer_handoff("pi");
}
#[test]
fn peer_handoff_reaches_codex() {
    check_peer_handoff("codex");
}
#[test]
fn peer_handoff_reaches_claude() {
    check_peer_handoff("claude-code");
}

#[test]
fn peer_handoff_reaches_opencode() {
    check_peer_handoff("opencode");
}
