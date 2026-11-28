use rusqlite::Connection;

use super::{StoreWriter, TestDatabase};
use crate::meeting::MeetingRequest;
use crate::schema::CallId;

#[test]
fn requests_reach_a_store_created_before_the_queue_existed_in_order_and_once() {
    let database = TestDatabase::new("meeting-requests");
    drop(StoreWriter::open(database.path()).expect("create store"));
    // A 0.7 store at the same schema version has no queue table yet.
    Connection::open(database.path())
        .expect("open plaintext store")
        .execute_batch("DROP TABLE meeting_requests")
        .expect("drop the queue");

    let cli = StoreWriter::open(database.path()).expect("reopen as the CLI");
    let call_id = CallId::generate();
    let requests = [
        MeetingRequest::Record(call_id.clone()),
        MeetingRequest::Prepare,
        MeetingRequest::Stop(call_id),
    ];
    for request in &requests {
        cli.request_meeting(request).expect("queue request");
    }

    let recorder = StoreWriter::open(database.path()).expect("open as the recorder");
    assert_eq!(
        recorder.take_meeting_requests().expect("take requests"),
        requests
    );
    assert_eq!(
        recorder.take_meeting_requests().expect("take again"),
        Vec::new()
    );
}
