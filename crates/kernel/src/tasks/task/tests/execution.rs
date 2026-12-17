// Copyright (C) 2026 Ryan Daum <ryan.daum@gmail.com> This program is free
// software: you can redistribute it and/or modify it under the terms of the GNU
// Affero General Public License as published by the Free Software Foundation,
// version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more
// details.
//
// You should have received a copy of the GNU Affero General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

use super::*;

/// Test that we can start a task and run it to completion.
#[test]
fn test_simple_run_return() {
    let (client, _sched) = setup_scheduler(&[]);
    let session = Arc::new(NoopClientSession::new());
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            "return 1 + 1;".to_string(),
            None,
            session,
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    let result = wait_result(&handle).unwrap();
    assert_eq!(result, v_int(2));
}

/// Killing the current task aborts it instead of completing successfully.
#[test]
fn test_kill_current_task() {
    let (client, _sched) = setup_scheduler(&[]);
    let session = Arc::new(NoopClientSession::new());
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            "kill_task(task_id()); return 1;".to_string(),
            None,
            session,
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    let err = wait_result(&handle).unwrap_err();
    assert_eq!(err, TaskOutcome::aborted(AbortReason::Killed, Kept::Yes));
}

/// Trigger a MOO VM exception
#[test]
fn test_simple_run_exception() {
    let (client, _sched) = setup_scheduler(&[]);
    let session = Arc::new(NoopClientSession::new());
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            "return 1 / 0;".to_string(),
            None,
            session,
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    let err = wait_result(&handle).unwrap_err();
    match err {
        TaskOutcome {
            kept: Kept::Yes,
            ending: TaskEnding::Aborted(AbortReason::Exception(ex)),
        } => {
            assert_eq!(ex.error.err_type(), E_DIV);
        }
        other => panic!("Expected an uncaught exception, got {other:?}"),
    }
}

/// notify() dispatches to the scheduler (no crash, returns successfully)
#[test]
fn test_notify_invocation() {
    let (client, _sched) = setup_scheduler(&[]);
    let session = Arc::new(NoopClientSession::new());
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            r#"notify(#0, "12345"); return 123;"#.to_string(),
            None,
            session,
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    let result = wait_result(&handle).unwrap();
    assert_eq!(result, v_int(123));
}

/// Run `code` as an eval with symbols and booleans enabled; return its result and the
/// events it committed.
fn eval_capturing(
    code: &str,
) -> (
    Result<Var, TaskOutcome>,
    Vec<moor_common::tasks::NarrativeEvent>,
) {
    let (client, _sched) = setup_scheduler(&[]);
    let session = Arc::new(MockClientSession::new());
    let features = FeaturesConfig {
        symbol_type: true,
        bool_type: true,
        ..Default::default()
    };
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            code.to_string(),
            None,
            session.clone(),
            Arc::new(features),
        )
        .unwrap();
    let result = wait_result(&handle);
    (result, session.committed())
}

fn aborted_with(result: Result<Var, TaskOutcome>) -> moor_var::ErrorCode {
    match result {
        Err(TaskOutcome {
            kept: Kept::Yes,
            ending: TaskEnding::Aborted(AbortReason::Exception(ex)),
        }) => ex.error.err_type(),
        other => panic!("expected an aborted task, got {other:?}"),
    }
}

/// emit_data() sends one event per recipient, flagged ephemeral only when asked.
#[test]
fn test_emit_data_recipients_and_ephemeral_option() {
    let (result, events) = eval_capturing(
        "emit_data({#0, #0}, 'game, 'positions, 1, ['ephemeral -> true]); \
         emit_data(#0, 'state, 'room, 2, ['ephemeral -> false]); \
         emit_data(#0, 'state, 'room, 3); return 1;",
    );
    assert_eq!(result, Ok(v_int(1)));
    let flags: Vec<bool> = events.iter().map(|event| event.is_ephemeral()).collect();
    assert_eq!(flags, vec![true, true, false, false]);
}

/// emit_data() rejects unknown options, non-boolean flags, and non-object recipients.
#[test]
fn test_emit_data_rejects_bad_arguments() {
    use moor_var::{E_INVARG, E_TYPE};
    for (code, error) in [
        ("emit_data(#0, 'a, 'b, 1, ['loud -> true]);", E_INVARG),
        ("emit_data(#0, 'a, 'b, 1, ['ephemeral -> 1]);", E_TYPE),
        ("emit_data({#0, 1}, 'a, 'b, 1);", E_TYPE),
        ("emit_data(\"#0\", 'a, 'b, 1);", E_TYPE),
    ] {
        let (result, events) = eval_capturing(code);
        assert_eq!(aborted_with(result), error, "{code}");
        let emitted = events
            .iter()
            .any(|event| matches!(event.event, moor_common::tasks::Event::Data { .. }));
        assert!(!emitted, "{code} emitted data");
    }
}

/// Trigger a task-suspend-resume via suspend(0) (commit-and-continue)
#[test]
fn test_simple_run_suspend() {
    let (client, _sched) = setup_scheduler(&[]);
    let session = Arc::new(NoopClientSession::new());
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            "suspend(0); return 123;".to_string(),
            None,
            session,
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    let result = wait_result(&handle).unwrap();
    assert_eq!(result, v_int(123));
}

/// Trigger a task-fork — fork spawns a child, parent returns its own value
#[test]
fn test_simple_run_fork() {
    let (client, _sched) = setup_scheduler(&[]);
    let session = Arc::new(NoopClientSession::new());
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            "fork (0) endfork return 123;".to_string(),
            None,
            session,
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    let result = wait_result(&handle).unwrap();
    assert_eq!(result, v_int(123));
}

/// listen() uses its `kind` option to choose the hosts, and does not pass it on to them;
/// unlisten() takes the kind as its second argument; listeners() reports each kind.
#[test]
fn test_listen_unlisten_and_listeners_name_kinds() {
    let system = Arc::new(MockClientSession::new());
    let (client, _sched) =
        start_scheduler_with_system(Box::new(setup_database(&[])), system.clone());
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            "listen(#0, 7000, [\"kind\" -> \"minecraft\", \"tls\" -> 0]); \
             listen(#0, 7001); unlisten(7000, \"minecraft\"); unlisten(7001); \
             return {`listen(#0, 7002, [\"kind\" -> 5]) ! ANY', listeners()};"
                .to_string(),
            None,
            Arc::new(NoopClientSession::new()),
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    let result = wait_result(&handle).unwrap();
    let error = result
        .index(&v_int(1), moor_var::IndexMode::OneBased)
        .unwrap();
    assert_eq!(
        error.as_error().map(|e| e.err_type()),
        Some(moor_var::E_TYPE)
    );
    let listeners = result
        .index(&v_int(2), moor_var::IndexMode::OneBased)
        .unwrap();
    assert_eq!(
        listeners,
        moor_var::v_list(&[moor_var::v_list(&[
            v_obj(SYSTEM_OBJECT),
            v_int(8888),
            moor_var::v_map(&[]),
            v_str("telnet"),
        ])])
    );
    assert_eq!(
        system.system(),
        vec![
            "listen: minecraft 7000 [\"tls\"]",
            "listen: telnet 7001 []",
            "unlisten: minecraft 7000",
            "unlisten: telnet 7001",
        ]
    );
}

/// When a wizard-owned `#0:do_command` yields mid-execution and returns 0, command parsing must
/// fall back under the commanding player's permissions rather than retaining wizard permissions
/// from `#0:do_command`.
#[test]
fn do_command_fallback_uses_player_permissions_for_command_matching() {
    let db = setup_database(&[]);
    let mut tx = db.new_world_state().unwrap();
    let room = tx
        .create_object(
            &system_permissions(),
            &NOTHING,
            &SYSTEM_OBJECT,
            BitEnum::new(),
            ObjectKind::NextObjid,
        )
        .unwrap();
    let player = tx
        .create_object(
            &system_permissions(),
            &NOTHING,
            &SYSTEM_OBJECT,
            BitEnum::new_with(ObjFlag::User) | ObjFlag::Programmer,
            ObjectKind::NextObjid,
        )
        .unwrap();
    tx.update_property(
        &system_permissions(),
        &player,
        Symbol::mk("owner"),
        &v_obj(player),
    )
    .unwrap();
    let secret_box = tx
        .create_object(
            &system_permissions(),
            &NOTHING,
            &SYSTEM_OBJECT,
            BitEnum::new(),
            ObjectKind::NextObjid,
        )
        .unwrap();
    tx.update_property(
        &system_permissions(),
        &secret_box,
        Symbol::mk("name"),
        &v_str("box"),
    )
    .unwrap();
    // Unreadable aliases property owned by wizard #0: non-wizard player must not match "secret".
    tx.define_property(
        &system_permissions(),
        &secret_box,
        &secret_box,
        Symbol::mk("aliases"),
        &SYSTEM_OBJECT,
        BitEnum::new(),
        Some(moor_var::v_list(&[v_str("secret")])),
    )
    .unwrap();
    tx.move_object(&system_permissions(), &player, &room)
        .unwrap();
    tx.move_object(&system_permissions(), &secret_box, &room)
        .unwrap();

    // Call a builtin before returning 0 so vm_dispatch syncs Task authority to #0 (wizard).
    tx.add_verb(
        &system_permissions(),
        &SYSTEM_OBJECT,
        vec![Symbol::mk("do_command")],
        &SYSTEM_OBJECT,
        VerbFlag::rxd(),
        VerbArgsSpec::this_none_this(),
        ProgramType::MooR(compile("tostr(1); return 0;", CompileOptions::default()).unwrap()),
    )
    .unwrap();
    tx.add_verb(
        &system_permissions(),
        &player,
        vec![Symbol::mk("poke")],
        &player,
        VerbFlag::rxd(),
        VerbArgsSpec {
            dobj: ArgSpec::Any,
            prep: PrepSpec::None,
            iobj: ArgSpec::None,
        },
        ProgramType::MooR(compile("return dobj;", CompileOptions::default()).unwrap()),
    )
    .unwrap();
    tx.commit().unwrap();

    let (client, _sched) = start_scheduler(Box::new(db));
    let handle = client
        .submit_command_task(
            &SYSTEM_OBJECT,
            &player,
            "poke secret",
            Arc::new(NoopClientSession::new()),
        )
        .unwrap();
    let result = wait_result(&handle).unwrap();
    assert_eq!(result, v_obj(moor_var::FAILED_MATCH));
}

/// Calling `schedule_stop()` on a pending schedule created earlier in the same transaction checks
/// schedule ownership instead of cancelling another owner's pending schedule.
#[test]
fn pending_schedule_stop_checks_owner_in_same_transaction() {
    let db = setup_database(&[]);
    let mut tx = db.new_world_state().unwrap();
    let non_wiz = tx
        .create_object(
            &system_permissions(),
            &NOTHING,
            &SYSTEM_OBJECT,
            BitEnum::new_with(ObjFlag::User) | ObjFlag::Programmer,
            ObjectKind::NextObjid,
        )
        .unwrap();
    tx.update_property(
        &system_permissions(),
        &non_wiz,
        Symbol::mk("owner"),
        &v_obj(non_wiz),
    )
    .unwrap();
    tx.add_verb(
        &system_permissions(),
        &SYSTEM_OBJECT,
        vec![Symbol::mk("noop")],
        &SYSTEM_OBJECT,
        VerbFlag::rxd(),
        VerbArgsSpec::this_none_this(),
        ProgramType::MooR(compile("return 1;", CompileOptions::default()).unwrap()),
    )
    .unwrap();
    tx.commit().unwrap();

    let (client, _sched) = start_scheduler(Box::new(db));
    let code = format!(
        r#"
        sid = schedule_at(#0, "noop", time() + 3600);
        set_task_perms({non_wiz});
        stop_err = `schedule_stop(sid) ! ANY';
        return {{sid, stop_err, schedule_valid(sid)}};
        "#
    );
    let handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            code,
            None,
            Arc::new(NoopClientSession::new()),
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    let result = wait_result(&handle).unwrap();
    let sid = result
        .index(&v_int(1), moor_var::IndexMode::OneBased)
        .unwrap()
        .as_integer()
        .unwrap();
    let stop_err = result
        .index(&v_int(2), moor_var::IndexMode::OneBased)
        .unwrap();
    let valid_before_commit = result
        .index(&v_int(3), moor_var::IndexMode::OneBased)
        .unwrap();
    assert_eq!(stop_err, moor_var::v_err(moor_var::E_PERM));
    assert_eq!(valid_before_commit, moor_var::v_bool(true));

    // After the task commits, the wizard-owned schedule must still exist.
    let check_handle = client
        .submit_eval_task(
            &SYSTEM_OBJECT,
            &SYSTEM_OBJECT,
            format!("return schedule_valid({sid});"),
            None,
            Arc::new(NoopClientSession::new()),
            Arc::new(FeaturesConfig::default()),
        )
        .unwrap();
    assert_eq!(wait_result(&check_handle).unwrap(), moor_var::v_bool(true));
}
