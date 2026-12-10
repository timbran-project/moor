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

#[test]
fn read_keeps_task_local_value() {
    let verb = Symbol::mk("read_task_local_helper");
    let (client, _sched) = setup_scheduler(&[TestVerb {
        name: verb,
        program: compile(
            "set_task_local(\"kept\"); line = read(); return {line, task_local()};",
            CompileOptions::default(),
        )
        .unwrap(),
        argspec: VerbArgsSpec::this_none_this(),
    }]);
    let player = Obj::mk_id(4);
    let session = Arc::new(MockClientSession::new());
    let handle = client
        .submit_verb_task(
            &player,
            &ObjectRef::Id(SYSTEM_OBJECT),
            verb,
            List::mk_list(&[]),
            v_empty_str(),
            &SYSTEM_OBJECT,
            session.clone(),
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let input_request_id = loop {
        if let Some((_, input_request_id, _)) = session.input_requests().into_iter().next() {
            break input_request_id;
        }
        assert!(Instant::now() < deadline, "input request timed out");
        std::thread::yield_now();
    };

    client
        .submit_requested_input(&player, &player, input_request_id, v_str("hello"))
        .unwrap();
    assert_eq!(
        wait_result(&handle).unwrap(),
        moor_var::v_list(&[v_str("hello"), v_str("kept")])
    );
}

#[test]
fn read_uses_task_player_when_authority_differs() {
    let verb = Symbol::mk("read_helper");
    let (client, _sched) = setup_scheduler(&[TestVerb {
        name: verb,
        program: compile("return read();", CompileOptions::default()).unwrap(),
        argspec: VerbArgsSpec::this_none_this(),
    }]);
    let player = Obj::mk_id(4);
    let session = Arc::new(MockClientSession::new());
    let handle = client
        .submit_verb_task(
            &player,
            &ObjectRef::Id(SYSTEM_OBJECT),
            verb,
            List::mk_list(&[]),
            v_empty_str(),
            &SYSTEM_OBJECT,
            session.clone(),
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let input_request_id = loop {
        if let Some((input_player, input_request_id, _)) =
            session.input_requests().into_iter().next()
        {
            assert_eq!(input_player, player);
            break input_request_id;
        }
        if let Ok((_, result)) = handle.receiver().try_recv() {
            match result.ending {
                TaskEnding::Suspended => {}
                TaskEnding::Completed(value) => {
                    panic!("read task returned before requesting input: {value:?}")
                }
                _ => panic!("read task ended before requesting input: {result:?}"),
            }
        }
        assert!(Instant::now() < deadline, "input request timed out");
        std::thread::yield_now();
    };

    client
        .submit_requested_input(&player, &player, input_request_id, v_str("hello"))
        .unwrap();
    assert_eq!(wait_result(&handle).unwrap(), v_str("hello"));
}

#[test]
fn read_can_target_another_player_with_wizard_authority() {
    let verb = Symbol::mk("read_other_helper");
    let (client, _sched) = setup_scheduler(&[TestVerb {
        name: verb,
        program: compile("return read(#0);", CompileOptions::default()).unwrap(),
        argspec: VerbArgsSpec::this_none_this(),
    }]);
    let task_player = Obj::mk_id(4);
    let input_player = SYSTEM_OBJECT;
    let session = Arc::new(MockClientSession::new());
    let handle = client
        .submit_verb_task(
            &task_player,
            &ObjectRef::Id(SYSTEM_OBJECT),
            verb,
            List::mk_list(&[]),
            v_empty_str(),
            &SYSTEM_OBJECT,
            session.clone(),
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let input_request_id = loop {
        if let Some((requested_player, input_request_id, _)) =
            session.input_requests().into_iter().next()
        {
            assert_eq!(requested_player, input_player);
            break input_request_id;
        }
        if let Ok((_, result)) = handle.receiver().try_recv() {
            match result.ending {
                TaskEnding::Suspended => {}
                TaskEnding::Completed(value) => {
                    panic!("read task returned before requesting input: {value:?}")
                }
                _ => panic!("read task ended before requesting input: {result:?}"),
            }
        }
        assert!(Instant::now() < deadline, "input request timed out");
        std::thread::yield_now();
    };

    client
        .submit_requested_input(
            &input_player,
            &input_player,
            input_request_id,
            v_str("remote"),
        )
        .unwrap();
    assert_eq!(wait_result(&handle).unwrap(), v_str("remote"));
}

/// Wait for the task to have asked for `count` lines of input, and return the latest request.
fn wait_for_input_request(session: &MockClientSession, count: usize) -> uuid::Uuid {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let requests = session.input_requests();
        if requests.len() >= count {
            return requests[count - 1].1;
        }
        assert!(Instant::now() < deadline, "input request timed out");
        std::thread::yield_now();
    }
}

#[test]
fn session_hears_each_time_its_task_stops() {
    let verb = Symbol::mk("read_twice_helper");
    let (client, _sched) = setup_scheduler(&[TestVerb {
        name: verb,
        program: compile(
            "first = read(); second = read(); return {first, second};",
            CompileOptions::default(),
        )
        .unwrap(),
        argspec: VerbArgsSpec::this_none_this(),
    }]);
    let player = Obj::mk_id(4);
    let session = Arc::new(MockClientSession::new());
    let handle = client
        .submit_verb_task(
            &player,
            &ObjectRef::Id(SYSTEM_OBJECT),
            verb,
            List::mk_list(&[]),
            v_empty_str(),
            &SYSTEM_OBJECT,
            session.clone(),
        )
        .unwrap();

    let first_request = wait_for_input_request(&session, 1);
    client
        .submit_requested_input(&player, &player, first_request, v_str("one"))
        .unwrap();
    let second_request = wait_for_input_request(&session, 2);
    client
        .submit_requested_input(&player, &player, second_request, v_str("two"))
        .unwrap();
    let result = moor_var::v_list(&[v_str("one"), v_str("two")]);
    assert_eq!(wait_result(&handle).unwrap(), result);

    // The session that started the task hears of each stop, and has the task's request for
    // input before it hears that the task stopped to ask. A stop names the answer the task was
    // running on, once.
    let task_id = handle.task_id();
    let suspended = TaskOutcome::suspended();
    assert_eq!(
        session.task_stops(),
        vec![
            (task_id, suspended.clone(), None, 1),
            (task_id, suspended, Some(first_request), 2),
            (
                task_id,
                TaskOutcome::completed(result),
                Some(second_request),
                2
            ),
        ]
    );
}
