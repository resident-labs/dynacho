#![allow(clippy::unwrap_used)]

use serde_json::json;

use crate::{
    EnrollMachineReq, EnrollMachineRes, ExecShellReq, ExecShellRes, ExecStatus, ExpectedPeer,
    GetMachineReq, GetMachineRes, ListMachinesRes, MachineProbe, MachineRecord, MachineState,
    MachineView, ProbeMachineReq, ProbeMachineRes, RemoveMachineReq, SetMachineStateReq,
    SshProfile,
};

fn sample_ssh() -> SshProfile {
    SshProfile {
        destination: "100.64.0.10".to_owned(),
        port: 22,
        user: "dyna".to_owned(),
        identity_file: "/etc/dynacho/keys/id_ed25519".to_owned(),
        host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER".to_owned(),
    }
}

fn sample_record() -> MachineRecord {
    MachineRecord {
        enrollment_id: "mch_0123456789abcdef01234567".to_owned(),
        slug: "ovh-rise5".to_owned(),
        label: "OVH Rise 5".to_owned(),
        state: MachineState::Active,
        exec_ssh: sample_ssh(),
    }
}

fn sample_probe() -> MachineProbe {
    MachineProbe {
        reachable: true,
        checked_at_ms: 1_700_000_000_000,
        os: "linux".to_owned(),
        arch: "x86_64".to_owned(),
        cpu_count: Some(16),
        memory_mb_total: Some(65_536),
        memory_mb_free: Some(40_960),
        detail: None,
    }
}

#[test]
fn machine_state_serializes_snake_case() {
    assert_eq!(serde_json::to_value(MachineState::Active).unwrap(), json!("active"));
    assert_eq!(serde_json::to_value(MachineState::Draining).unwrap(), json!("draining"));
    assert_eq!(serde_json::to_value(MachineState::Disabled).unwrap(), json!("disabled"));
}

#[test]
fn enroll_and_list_wire_types_roundtrip() {
    let req = EnrollMachineReq {
        slug: "ovh-rise5".to_owned(),
        label: "OVH Rise 5".to_owned(),
        state: Some(MachineState::Draining),
        exec_ssh: sample_ssh(),
    };
    let req_roundtrip: EnrollMachineReq =
        serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
    assert_eq!(req_roundtrip, req);

    let res = EnrollMachineRes {
        record: sample_record(),
    };
    let res_roundtrip: EnrollMachineRes =
        serde_json::from_value(serde_json::to_value(&res).unwrap()).unwrap();
    assert_eq!(res_roundtrip, res);

    let list = ListMachinesRes {
        machines: vec![MachineView {
            record: sample_record(),
            probe: Some(sample_probe()),
        }],
    };
    let list_roundtrip: ListMachinesRes =
        serde_json::from_value(serde_json::to_value(&list).unwrap()).unwrap();
    assert_eq!(list_roundtrip, list);
}

#[test]
fn lifecycle_and_probe_wire_types_roundtrip() {
    let get_req = GetMachineReq {
        enrollment_id: "mch_1".to_owned(),
    };
    assert_eq!(
        serde_json::from_value::<GetMachineReq>(serde_json::to_value(&get_req).unwrap()).unwrap(),
        get_req
    );
    let get_res = GetMachineRes { machine: None };
    assert_eq!(serde_json::to_value(&get_res).unwrap(), json!({}));

    let set_req = SetMachineStateReq {
        enrollment_id: "mch_1".to_owned(),
        state: MachineState::Disabled,
    };
    assert_eq!(
        serde_json::from_value::<SetMachineStateReq>(serde_json::to_value(&set_req).unwrap())
            .unwrap(),
        set_req
    );

    let rm_req = RemoveMachineReq {
        enrollment_id: "mch_1".to_owned(),
    };
    assert_eq!(
        serde_json::from_value::<RemoveMachineReq>(serde_json::to_value(&rm_req).unwrap()).unwrap(),
        rm_req
    );

    let probe_req = ProbeMachineReq {
        enrollment_id: "mch_1".to_owned(),
    };
    assert_eq!(
        serde_json::from_value::<ProbeMachineReq>(serde_json::to_value(&probe_req).unwrap())
            .unwrap(),
        probe_req
    );

    let probe_res = ProbeMachineRes {
        probe: sample_probe(),
    };
    assert_eq!(
        serde_json::from_value::<ProbeMachineRes>(serde_json::to_value(&probe_res).unwrap())
            .unwrap(),
        probe_res
    );
}

#[test]
fn exec_shell_wire_types_roundtrip() {
    assert_eq!(serde_json::to_value(ExecStatus::Done).unwrap(), json!("done"));
    assert_eq!(serde_json::to_value(ExecStatus::Failed).unwrap(), json!("failed"));
    assert_eq!(
        serde_json::to_value(ExecStatus::UnknownInterrupted).unwrap(),
        json!("unknown_interrupted")
    );

    let req = ExecShellReq {
        enrollment_id: "mch_1".to_owned(),
        expected_peer: ExpectedPeer {
            destination: "100.64.0.10".to_owned(),
            port: 22,
            user: "dyna".to_owned(),
            host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBERERERERERERERERERERERERERERERERERERERERER".to_owned(),
        },
        command: "uname -a".to_owned(),
        cwd: Some("/srv/app".to_owned()),
        timeout_ms: Some(10_000),
        max_output_bytes: Some(4096),
    };
    assert_eq!(
        serde_json::from_value::<ExecShellReq>(serde_json::to_value(&req).unwrap()).unwrap(),
        req
    );

    let res = ExecShellRes {
        ok: true,
        exit_code: Some(0),
        stdout: "Linux\n".to_owned(),
        stderr: String::new(),
        truncated: false,
        status: ExecStatus::Done,
    };
    assert_eq!(
        serde_json::from_value::<ExecShellRes>(serde_json::to_value(&res).unwrap()).unwrap(),
        res
    );
}
