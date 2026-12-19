//! Alternative for the comparison only: put the unsaved FIFO in one
//! holder. Each independent sender submits bounded frames. A partial
//! frame cannot reserve queue space or hold the shared mutex.
use super::*;
const PORT: usize = 100;
const FRAME: usize = 16 * 1024;

pub fn emit(out: &mut impl Write, i: usize, step: usize) -> io::Result<()> {
    let size = if Path::new("broker-Concurrent").is_file()
        && (7..=8).contains(&i)
        && (7..=8).contains(&step)
    {
        SEAT / 2
    } else if i != step {
        return Ok(());
    } else if step == 8 && Path::new("broker-Stream").is_file() {
        3 * SEAT + 1
    } else {
        SEAT
    };
    out.write_all(b"~")?;
    let block = [b'a' + i as u8; FRAME];
    for offset in (0..size).step_by(FRAME) {
        out.write_all(&block[..FRAME.min(size - offset)])?;
    }
    out.write_all(b"|")?;
    out.flush()
}

#[derive(Clone)]
pub struct Address {
    dir: PathBuf,
    run: Uuid,
    manager: usize,
}

#[derive(Default)]
pub struct Bank {
    queue: Memory,
    ids: [Birth; 10],
    read: [u64; 10],
    peak: usize,
    max: usize,
    dirty: bool,
    released: bool,
    issued: u64,
    uncommitted: Value,
}
impl Bank {
    fn publish(&mut self, i: usize, id: Birth, data: &[u8]) {
        self.ids[i] = id;
        self.queue.push(id, data);
        self.read[i] += data.len() as u64;
        self.peak = self
            .peak
            .max(self.ids.iter().map(|x| self.queue.pending(*x)).sum());
        self.max = self.max.max(self.queue.pending(id));
        self.dirty = true;
    }
    pub fn poll(&mut self, dir: &Path) -> io::Result<()> {
        if !self.released && dir.join("release-1").is_file() {
            require(
                self.queue.release(self.ids[1], SEAT as u64),
                "wrong release",
            )?;
            self.released = true;
            self.dirty = true;
        }
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let pending = self.ids.map(|id| self.queue.pending(id));
        let lost = self.ids.map(|id| self.queue.lost(id));
        record(
            &dir.join("queue.json"),
            &json!({"pending":pending,"read":self.read,"lost":lost,
            "used":pending.iter().sum::<usize>(),"peak":self.peak,"max":self.max,
            "issued":self.issued,"uncommitted":self.uncommitted}),
        )
    }
}

type Shared = Arc<Mutex<Bank>>;
fn receive(mut link: os::Link, peer: u32, addr: Address, q: Shared) -> io::Result<()> {
    link.set_read_timeout(Some(Duration::from_secs(60)))?;
    let (i, id): (usize, Birth) = frame(&mut link)?;
    require(i < 10 && id != [0; 16], "wrong producer")?;
    let owner = if addr.manager == 0 { 0 } else { i };
    let ready: Value = read(&addr.dir.join(format!("ready-{owner}.json")))?;
    let pid: ProcessId = serde_json::from_value(ready["process"].clone())?;
    require(pid.pid == peer && pid.is_running(), "unrecognized producer")?;
    let mut data = [0; FRAME];
    loop {
        let mut size = [0; 4];
        link.read_exact(&mut size)?;
        let n = u32::from_le_bytes(size) as usize;
        require(n > 0 && n <= FRAME, "bad frame size")?;
        // Ordering ticket for the interruption trial only. Commit order
        // across independent streams is completion order, not ticket order.
        let ticket = {
            let mut bank = q.lock().unwrap();
            bank.issued += 1;
            bank.issued
        };
        link.write_all(&ticket.to_le_bytes())?;
        let mut received = 0;
        while received < n {
            match link.read(&mut data[received..n]) {
                Ok(0) => break,
                Ok(count) => received += count,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if received < n {
            let mut bank = q.lock().unwrap();
            bank.uncommitted = json!({"seat":i,"ticket":ticket,"received":received,"len":n});
            bank.dirty = true;
            return Err(io::Error::other("abandoned frame"));
        }
        q.lock().unwrap().publish(i, id, &data[..n]);
        link.write_all(&[2])?;
    }
}

pub fn start(
    dir: &Path,
    plan: &Plan,
    i: usize,
    a: &Arc<Mutex<Area>>,
) -> io::Result<Option<Shared>> {
    let addr = Address {
        dir: dir.to_owned(),
        run: plan.run,
        manager: plan.count() - 1,
    };
    a.lock().unwrap().broker = Some(addr.clone());
    if i != addr.manager {
        return Ok(None);
    }
    let q = Shared::default();
    let bank = q.clone();
    let run = plan.run;
    thread::spawn(move || {
        let _ = os::serve(run, PORT, |s, peer| {
            if let Ok(s) = s.try_clone() {
                let addr = addr.clone();
                let q = bank.clone();
                thread::spawn(move || {
                    let _ = receive(s, peer, addr, q);
                });
            }
        });
    });
    let start = Instant::now();
    while !PathBuf::from(format!("/tmp/bt291-{run}-{PORT}/socket")).exists() {
        require(start.elapsed() < Duration::from_secs(5), "missing broker")?;
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(dir.join("broker-ready"), [])?;
    Ok(Some(q))
}

pub struct Sender {
    addr: Address,
    i: usize,
    id: Birth,
    link: Option<os::Link>,
    failed: usize,
}
impl Sender {
    pub fn new(addr: Address, i: usize, id: Birth) -> Self {
        Self {
            addr,
            i,
            id,
            link: None,
            failed: 0,
        }
    }
    fn submit(&mut self, data: &[u8]) -> io::Result<()> {
        let dir = &self.addr.dir;
        if self.link.is_none() {
            let ready: Value = read(&dir.join(format!("ready-{}.json", self.addr.manager)))?;
            let pid: ProcessId = serde_json::from_value(ready["process"].clone())?;
            require(pid.is_running(), "manager gone")?;
            let mut s = os::connect(self.addr.run, PORT, pid.pid)?;
            s.set_read_timeout(Some(Duration::from_secs(6)))?;
            s.set_write_timeout(Some(Duration::from_secs(6)))?;
            write_frame(&mut s, &(self.i, self.id))?;
            self.link = Some(s);
        }
        let s = self.link.as_mut().unwrap();
        s.write_all(&(data.len() as u32).to_le_bytes())?;
        let mut ticket = [0; 8];
        s.read_exact(&mut ticket)?;
        require(u64::from_le_bytes(ticket) > 0, "reservation failed")?;
        if self.i == 8
            && (dir.join("broker-Reserved").is_file() || dir.join("broker-Writing").is_file())
        {
            if dir.join("broker-Writing").is_file() {
                require(data.len() > 1, "need split frame")?;
                s.write_all(&data[..data.len() / 2])?;
            }
            fs::write(dir.join("cut-broker"), [])?;
            thread::sleep(Duration::from_secs(30));
            return Err(io::Error::other("missed interruption"));
        }
        s.write_all(data)?;
        let mut ack = [0];
        s.read_exact(&mut ack)?;
        require(ack == [2], "missing commit")
    }
    pub fn send(&mut self, data: &[u8]) {
        for part in data.chunks(FRAME) {
            let failure = if self.failed > 0 {
                true
            } else if let Err(e) = self.submit(part) {
                let _ = record(
                    &self.addr.dir.join(format!("error-broker-{}.json", self.i)),
                    &e.to_string(),
                );
                true
            } else {
                false
            };
            if failure {
                self.link = None;
                self.failed += part.len();
                if self.failed >= SEAT {
                    let _ = record(
                        &self.addr.dir.join(format!("failed-{}.json", self.i)),
                        &json!({"discarded":self.failed,"confirmed":false}),
                    );
                }
            }
        }
    }
}
