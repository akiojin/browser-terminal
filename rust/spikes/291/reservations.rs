//! One handoff of an entire 8 MiB block, for a known, ordered workload.
//! Holders 0 through 7 start with one block each. Holder 9 runs the ledger and
//! has no measured output. Only holder 8 can request the oldest block.
//! All metadata is confined to this run. The PTY reader never polls files.
use super::*;
use browser_terminal::supervisor::replay::Notice;

const NEXT: usize = 8;
const LEDGER: usize = 9;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Row {
    holder: ProcessId,
    birth: Uuid,
    read: u64,
    pending: usize,
    lost: u64,
    credit: Option<usize>,
    notice: Option<Notice>,
}

#[derive(Serialize, Deserialize)]
struct Request {
    owner: Uuid,
    next: Uuid,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    next: Uuid,
    gone: bool,
    retired: Row,
}

pub struct Probe<'a> {
    dir: &'a Path,
    i: usize,
    by_seat: bool,
    holder: ProcessId,
    area: &'a Mutex<Area>,
    last: Vec<Row>,
    requested: Option<Request>,
    done: bool,
}

impl<'a> Probe<'a> {
    pub fn new(dir: &'a Path, i: usize, by_seat: bool, area: &'a Mutex<Area>) -> Self {
        area.lock().unwrap().credit = by_seat.then_some(i < NEXT);
        Self {
            dir,
            i,
            by_seat,
            holder: ProcessId::current(),
            area,
            last: vec![],
            requested: None,
            done: false,
        }
    }

    fn rows(&self) -> Vec<Row> {
        let a = self.area.lock().unwrap();
        a.seats
            .iter()
            .enumerate()
            .map(|(slot, &id)| Row {
                holder: self.holder,
                birth: Uuid::from_bytes(id),
                read: a.received[slot],
                pending: a.memory.pending(id),
                lost: a.memory.lost(id),
                credit: a.credit.map(|yes| if yes { SEAT } else { 0 }),
                notice: a.memory.notice(id, 0),
            })
            .collect()
    }

    pub fn poll(&mut self) -> io::Result<()> {
        // Publish counters after dropping the lock, including the zero-byte
        // acknowledgement. The driver never writes a credit or receipt.
        let rows = self.rows();
        if rows != self.last {
            record(&self.dir.join(format!("budget-{}.json", self.i)), &rows)?;
            self.last = rows;
        }
        if !self.by_seat || self.done || self.dir.join("quit").exists() {
            return Ok(());
        }
        let revoke = self.dir.join("revoke.json");
        let grant = self.dir.join("grant.json");
        let id = *self.last[0].birth.as_bytes();
        match self.i {
            LEDGER if self.dir.join("request-block").is_file() => self.transfer(&revoke, &grant)?,
            0 if revoke.is_file() => {
                let request: Request = read(&revoke)?;
                require(request.owner.as_bytes() == &id, "wrong retiring birth")?;
                let mut a = self.area.lock().unwrap();
                a.memory.evict_prefix(id, SEAT)?;
                a.credit = Some(false);
                self.done = true;
            }
            NEXT if grant.is_file() => {
                let g: Grant = read(&grant)?;
                require(
                    g.next.as_bytes() == &id
                        && g.retired.pending == 0
                        && g.retired.credit == Some(0),
                    "unconfirmed handoff",
                )?;
                self.area.lock().unwrap().credit = Some(true);
                self.done = true;
            }
            _ => (),
        }
        Ok(())
    }

    fn seat(&self, i: usize) -> io::Result<Row> {
        let [row]: [Row; 1] = read(&self.dir.join(format!("budget-{i}.json")))?;
        let result: spawn::RelayResult = read(&self.dir.join(format!("result-{i}.json")))?;
        require(result.started == Some(row.holder), "wrong budget holder")?;
        Ok(row)
    }

    fn transfer(&mut self, revoke: &Path, grant: &Path) -> io::Result<()> {
        let mut owner = self.seat(0)?;
        let Some(request) = &self.requested else {
            // The test submits the next demand only after eight complete
            // blocks have been observed in order, with no further writes.
            for i in 0..NEXT {
                let row = self.seat(i)?;
                require(
                    row.credit == Some(SEAT) && row.pending == SEAT && row.read == SEAT as u64,
                    "incomplete reservation",
                )?;
            }
            let request = Request {
                owner: owner.birth,
                next: self.seat(NEXT)?.birth,
            };
            record(revoke, &request)?;
            self.requested = Some(request);
            return Ok(());
        };
        require(owner.birth == request.owner, "owner changed during handoff")?;
        let gone = owner.credit != Some(0);
        if gone {
            // Silence, a timeout, or an inability to query the process does
            // not free credit. Require positive evidence of a vanished pid.
            let pid = owner.holder.pid as i32;
            // SAFETY: signal zero only queries the known positive pid.
            if pid <= 0
                || unsafe { libc::kill(pid, 0) } == 0
                || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
            {
                return Ok(());
            }
            // The last complete sample is known. Decoder state died with
            // its owner, so no resume point can be asserted.
            owner.pending = 0;
            owner.lost = owner.read;
            owner.credit = Some(0);
            owner.notice = Some(Notice {
                from: 0,
                evicted_to: owner.read,
                resume: None,
            });
        }
        require(
            owner.pending == 0 && owner.lost == owner.read,
            "incomplete release",
        )?;
        record(
            grant,
            &Grant {
                next: request.next,
                gone,
                retired: owner,
            },
        )?;
        self.done = true;
        Ok(())
    }
}
