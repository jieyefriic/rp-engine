//! A single writer appends a durable start marker before each dispatch.
//! A missing outcome is ambiguous and never treated as permission to rerun.
use super::{BatchError, Event, Invalid, Item, Record, Result};
use crate::PreparedWorkflow;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::OpenOptions,
    io::SeekFrom,
    path::Path,
};
use tokio::{
    fs::File,
    io::{AsyncBufReadExt, AsyncSeekExt, AsyncWriteExt, BufReader},
};

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u8,
    workflow: String,
    records: String,
}

fn fingerprint(value: &impl Serialize) -> Result<String> {
    let invalid = |_| Invalid("cannot fingerprint batch".into());
    let mut canonical = serde_json::to_value(value).map_err(invalid)?;
    canonical.sort_all_objects();
    let mut digest = Sha256::new();
    serde_json::to_writer(&mut digest, &canonical).map_err(invalid)?;
    Ok(format!("{:x}", digest.finalize()))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    change: Event,
}

pub(super) struct Journal {
    file: File,
    line: usize,
    torn_at: Option<u64>,
}

impl Journal {
    pub(super) async fn open(
        path: &Path,
        workflow: &PreparedWorkflow,
        inputs: &BTreeMap<String, Record>,
        items: &mut HashMap<String, Item>,
    ) -> Result<Self> {
        let expected = Header {
            version: 1,
            workflow: fingerprint(workflow)?,
            records: fingerprint(inputs)?,
        };
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(Invalid("journal must be a regular file".into()));
        }
        file.try_lock()
            .map_err(|_| Invalid("cannot exclusively lock this journal".into()))?;
        let mut reader = BufReader::new(File::from_std(file));
        let mut buf = Vec::new();
        let mut line = 0;
        let mut offset = 0;
        let mut torn_at = None;
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf).await?;
            if n == 0 {
                break;
            }
            if buf.last() != Some(&b'\n') {
                if line == 0 {
                    return Err(BatchError::Corrupt(1));
                }
                // A torn final append never authorized another dispatch. Repair
                // only on the next write, after the full request was validated.
                torn_at = Some(offset);
                break;
            }
            offset += n as u64;
            line += 1;
            if line == 1 {
                let header: Header =
                    serde_json::from_slice(&buf).map_err(|_| BatchError::Corrupt(1))?;
                if expected != header {
                    return Err(Invalid(
                        "journal belongs to a different workflow, record set or format".into(),
                    ));
                }
            } else {
                let entry: Entry =
                    serde_json::from_slice(&buf).map_err(|_| BatchError::Corrupt(line))?;
                items
                    .get_mut(&entry.id)
                    .ok_or(BatchError::Corrupt(line))?
                    .apply(entry.change, line)?;
            }
        }
        let mut log = Self {
            file: reader.into_inner(),
            line,
            torn_at,
        };
        if line == 0 {
            log.append(&expected).await?;
        }
        Ok(log)
    }

    async fn append(&mut self, value: &impl Serialize) -> Result<()> {
        let mut bytes =
            serde_json::to_vec(value).map_err(|_| Invalid("cannot encode journal entry".into()))?;
        bytes.push(b'\n');
        if let Some(offset) = self.torn_at.take() {
            self.file.set_len(offset).await?;
            self.file.seek(SeekFrom::Start(offset)).await?;
        }
        self.file.write_all(&bytes).await?;
        self.file.flush().await?;
        self.file.sync_all().await?;
        self.line += 1;
        Ok(())
    }

    pub(super) async fn record(&mut self, id: &str, item: &mut Item, change: Event) -> Result<()> {
        let entry = Entry {
            id: id.into(),
            change,
        };
        self.append(&entry).await?;
        item.apply(entry.change, self.line)
    }
}
