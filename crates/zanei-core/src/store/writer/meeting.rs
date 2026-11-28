//! The queue of meeting commands: the CLI appends, the recorder takes them in order.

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

    /// Removes and returns every queued request, oldest first, so each is handled once.
    pub fn take_meeting_requests(&self) -> Result<Vec<MeetingRequest>, StoreError> {
        let transaction = self.connection.unchecked_transaction()?;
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
