use super::climb::{get, grant_lead, submit};
use super::*;

#[test]
fn the_submit_response_names_the_derived_decider() {
    let host = FakeHost::default();
    let first = submit(&host, "worker", "github.edit");
    assert_eq!(first.decider, Some(Principal::session("root")));
    assert_eq!(get(&host, &first.id).decider, first.decider);
    grant_lead(&host, "github.*");
    let second = submit(&host, "worker", "github.merge");
    assert_eq!(second.decider, Some(Principal::session("lead")));
    assert_eq!(get(&host, &second.id).decider, second.decider);
}
