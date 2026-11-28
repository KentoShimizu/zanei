//! The queue of meeting commands: the CLI appends, the recorder takes them in order.

use rusqlite::{ErrorCode, Transaction, TransactionBehavior};

use crate::meeting::MeetingRequest;
use crate::schema::CallId;

use super::{StoreError, StoreWriter};

const RECORD: &str = "record";
const STOP: &str = "stop";
const PREPARE: &str = "prepare";

impl StoreWriter {
    pub fn request_meeting(&self, request: &MeetingRequest) -> Result<(), StoreError> {
        let (kind, call_id) = match request {
            MeetingRequest::Record(call_id) => (RECORD, Some(call_id.as_str())),
            MeetingRequest::Stop(call_id) => (STOP, Some(call_id.as_str())),
            MeetingRequest::Prepare => (PREPARE, None),
        };
        self.connection.execute(
            "INSERT INTO meeting_requests(kind, call_id) VALUES (?1, ?2)",
            rusqlite::params![kind, call_id],
        )?;
        Ok(())
    }

    /// Removes and returns every queued request, oldest first, so each is handled once. While
    /// another connection holds the write lock, nothing is taken: the requests stay queued for
    /// the next call. The transaction takes the write lock first, so a request queued meanwhile
    /// cannot invalidate its read.
    pub fn take_meeting_requests(&self) -> Result<Vec<MeetingRequest>, StoreError> {
        let transaction =
            match Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate) {
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if matches!(
                        error.code,
                        ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
                    ) =>
                {
                    return Ok(Vec::new());
                }
                started => started?,
            };
        let rows = transaction
            .prepare("SELECT kind, call_id FROM meeting_requests ORDER BY sequence")?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        transaction.execute("DELETE FROM meeting_requests", [])?;
        let requests = rows
            .into_iter()
            .map(|(kind, call_id)| decode(&kind, call_id.as_deref()))
            .collect::<Result<_, _>>()?;
        transaction.commit()?;
        Ok(requests)
    }
}

fn decode(kind: &str, call_id: Option<&str>) -> Result<MeetingRequest, StoreError> {
    let call_id = || {
        call_id
            .and_then(|value| CallId::parse(value).ok())
            .ok_or(StoreError::InvalidDaemonState("meeting request call_id"))
    };
    match kind {
        RECORD => Ok(MeetingRequest::Record(call_id()?)),
        STOP => Ok(MeetingRequest::Stop(call_id()?)),
        PREPARE => Ok(MeetingRequest::Prepare),
        _ => Err(StoreError::InvalidDaemonState("meeting request kind")),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rusqlite::Connection;

    use super::{MeetingRequest, StoreWriter};
    use crate::store::tests::TestDatabase;

    #[test]
    fn a_request_queued_by_another_connection_meanwhile_waits_for_the_next_take() {
        let database = TestDatabase::new("meeting-request-contention");
        let recorder = StoreWriter::open(database.path()).expect("recorder");
        recorder
            .connection
            .busy_timeout(Duration::ZERO)
            .expect("no busy wait");
        let cli = Connection::open(database.path()).expect("CLI connection");
        cli.execute_batch("BEGIN IMMEDIATE; INSERT INTO meeting_requests(kind) VALUES ('prepare')")
            .expect("CLI writes without committing yet");

        assert_eq!(recorder.take_meeting_requests().expect("busy take"), []);
        cli.execute_batch("COMMIT").expect("commit");
        let taken = recorder.take_meeting_requests().expect("take");
        assert_eq!(taken, [MeetingRequest::Prepare]);
    }
}
