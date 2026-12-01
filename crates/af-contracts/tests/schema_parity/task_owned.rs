use super::{assert_invalid, assert_valid};
use af_contracts::schema_versions::TASK_INSPECTION_FILE;
use af_contracts::task::execution::TaskExecutionRecordV1;
use af_contracts::task::owned_children::{TaskOwnedChildSetV1, TaskOwnedChildV1};
use serde_json::json;

fn id(c: char) -> String {
    format!("sha256:{}", c.to_string().repeat(64))
}

#[test]
fn experimental_execution_records_round_trip_on_the_one_record_wire() {
    for record in [
        TaskExecutionRecordV1::ExperimentPrepared {
            prepared_id: id('1'),
        },
        TaskExecutionRecordV1::ExperimentPlanDecided {
            prepared_id: id('1'),
            decision_id: id('2'),
        },
        TaskExecutionRecordV1::ExperimentChildrenRegistered {
            prepared_id: id('1'),
            decision_id: id('2'),
            child_plan_id: id('3'),
        },
    ] {
        record.validate().unwrap();
        let value = serde_json::to_value(&record).unwrap();
        assert_valid("task-execution-record-v5.json", &value);
        assert_eq!(
            serde_json::from_value::<TaskExecutionRecordV1>(value.clone()).unwrap(),
            record
        );
        let mut bad = value;
        bad["prepared_id"] = json!("not-a-digest");
        assert_invalid(
            "task-execution-record-v5.json",
            &bad,
            "invalid experiment identity",
        );
        assert!(
            serde_json::from_value::<TaskExecutionRecordV1>(bad)
                .map_or(true, |r| r.validate().is_err())
        );
    }
}

#[test]
fn owned_inspection_pairs_each_execution_record_with_its_exact_type() {
    let value = json!({
        "schema":af_contracts::schema_versions::TASK_INSPECTION, "task_id":"review-task", "revision_id":id('1'),
        "phase":{"kind":"running"}, "state":{"phase":"running","outcome":null,"cause":null,"next_action":null}, "clock":{"wall_ms":60000,"started_unix_ms":1,"deadline_unix_ms":60001}, "plan_id":id('2'), "chargeable_tokens":"7", "attempts":1,
        "history":[], "run_reports":[],
        "execution_records":[
            {"artifact_id":id('3'),"artifact_type":"af/TaskExecutionRecord@5","record":{"kind":"invocation","invocation_id":id('4')}},
            {"artifact_id":id('5'),"artifact_type":"af/TaskExecutionRecord@5","record":{"kind":"owned_children_registered","child_set_id":id('6')}}
        ],
        "owned_child_sets":[{"artifact_id":id('6'),"artifact_type":"af/TaskOwnedChildSet@1","record":{
            "plan_id":id('2'), "parent_invocation_id":id('4'), "source_artifact_id":id('7'),
            "children":[{"node":"root.scatter.slice1","source_item_id":id('8'),"invocation_id":id('9')}]
        }}]
    });
    assert_valid(TASK_INSPECTION_FILE, &value);
    for (pointer, bad_value) in [
        (
            "/execution_records/1/artifact_type",
            json!("af/TaskExecutionRecord@4"),
        ),
        (
            "/execution_records/0/record/kind",
            json!("owned_children_registered"),
        ),
        (
            "/owned_child_sets/0/artifact_type",
            json!("af/TaskOutput@1"),
        ),
        ("/chargeable_tokens", json!(7)),
    ] {
        let mut bad = value.clone();
        *bad.pointer_mut(pointer).unwrap() = bad_value;
        assert_invalid(TASK_INSPECTION_FILE, &bad, pointer);
    }
    let mut bad = value.clone();
    bad["owned_child_sets"][0]["record"]["children"][0]["allowance"] = json!(100);
    assert_invalid(
        TASK_INSPECTION_FILE,
        &bad,
        "registry data cannot invent authority",
    );
}

#[test]
fn owned_registration_data_preserves_exact_items_without_granting_authority() {
    let set = TaskOwnedChildSetV1 {
        plan_id: id('a'),
        parent_invocation_id: id('b'),
        source_artifact_id: id('c'),
        children: vec![TaskOwnedChildV1 {
            node: "root.scatter.slice0".into(),
            source_item_id: id('d'),
            invocation_id: id('e'),
        }],
    };
    set.validate().unwrap();
    assert_eq!(
        set.artifact_refs(),
        vec![id('a'), id('b'), id('c'), id('d'), id('e')]
    );
    let value = serde_json::to_value(&set).unwrap();
    assert_valid("task-owned-child-set-v1.json", &value);
    for (pointer, invalid) in [
        ("/plan_id", json!("invented")),
        ("/children/0/node", json!("root.scatter#0")),
        ("/children/0/source_item_id", json!("slice:logical")),
    ] {
        let mut bad = value.clone();
        *bad.pointer_mut(pointer).unwrap() = invalid;
        assert_invalid("task-owned-child-set-v1.json", &bad, pointer);
        assert!(
            serde_json::from_value::<TaskOwnedChildSetV1>(bad)
                .unwrap()
                .validate()
                .is_err()
        );
    }
    let mut authority = value.clone();
    authority["children"][0]["max_attempts"] = json!(2);
    assert_invalid(
        "task-owned-child-set-v1.json",
        &authority,
        "data cannot carry authority",
    );
    assert!(serde_json::from_value::<TaskOwnedChildSetV1>(authority).is_err());
    let mut empty = set.clone();
    empty.children.clear();
    empty.validate().unwrap();
    assert_valid(
        "task-owned-child-set-v1.json",
        &serde_json::to_value(empty).unwrap(),
    );
    for duplicate in 0..3 {
        let mut bad = set.clone();
        let mut child = TaskOwnedChildV1 {
            node: "root.scatter.slice1".into(),
            source_item_id: id('f'),
            invocation_id: id('0'),
        };
        match duplicate {
            0 => child.node = set.children[0].node.clone(),
            1 => child.source_item_id = set.children[0].source_item_id.clone(),
            _ => child.invocation_id = set.children[0].invocation_id.clone(),
        };
        bad.children.push(child);
        assert!(bad.validate().is_err());
    }
}

#[test]
fn owned_lifecycle_records_round_trip_on_the_one_record_wire() {
    for record in [
        TaskExecutionRecordV1::OwnedChildrenRegistered {
            child_set_id: id('a'),
        },
        TaskExecutionRecordV1::OwnedChildPublished {
            child_set_id: id('a'),
            output_id: id('b'),
            attempt_id: "x".repeat(26),
        },
        TaskExecutionRecordV1::OwnedChildrenCompleted {
            child_set_id: id('a'),
            output_id: id('b'),
        },
    ] {
        record.validate().unwrap();
        let value = serde_json::to_value(&record).unwrap();
        assert_valid("task-execution-record-v5.json", &value);
        assert_eq!(
            serde_json::from_value::<TaskExecutionRecordV1>(value.clone()).unwrap(),
            record
        );
        for invalid in [json!(null), json!("not-a-digest")] {
            let mut bad = value.clone();
            bad["child_set_id"] = invalid;
            assert_invalid(
                "task-execution-record-v5.json",
                &bad,
                "invalid child identity",
            );
            assert!(
                serde_json::from_value::<TaskExecutionRecordV1>(bad)
                    .map_or(true, |r| r.validate().is_err())
            );
        }
        let mut bad = value;
        bad["reserved_tokens"] = json!(1);
        assert_invalid(
            "task-execution-record-v5.json",
            &bad,
            "no reservation authority",
        );
        assert!(serde_json::from_value::<TaskExecutionRecordV1>(bad).is_err());
    }
    let invocation = TaskExecutionRecordV1::Invocation {
        invocation_id: id('a'),
    };
    assert_eq!(
        serde_json::to_value(&invocation).unwrap(),
        json!({"kind":"invocation","invocation_id":id('a')})
    );
}
