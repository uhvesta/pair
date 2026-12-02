//! The conformance suite against the VS Code extension (editors/vscode).

use pair_testkit::{EditorKind, conformance_tests};

conformance_tests!(
    EditorKind::Vscode,
    handshake,
    cadence_and_single_undo,
    preemption,
    narrate_point_select,
    run_confirmation,
    listen_and_turns,
    outside_edit_replay,
    read_and_end,
    typing_speed,
);
