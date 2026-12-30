//! UVM-Virtax executor: one process for one CUDA process of a guest.
//!
//! It owns the guest's CUDA session and outlives its connections. `gpud` hands
//! it connections and tells it when to stop between two requests, so that the
//! device memory and the session can be saved, and rebuilt in another executor.
//!
//! Everything runs on one thread: a request is never interrupted, and `gpud` is
//! heard before each one. A guest that stops reading or writing holds nothing
//! up, because no call here waits for it.

mod control;
mod steer;

use control::{Message, SessionInfo};
use smolvm_cuda::host::arena::{ARENA_BASE, ARENA_LEN};
use smolvm_cuda::host::{Backend, CpuBackend, GpuBackend, Session};
use smolvm_cuda::proto::MAX_MSG;
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::TcpStream;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How often to look for a `gpud` that went away.
const RECONNECT: Duration = Duration::from_secs(1);
/// Bytes taken from the guest between two looks at `gpud`.
const READ: usize = 1 << 20;
/// Bytes moved at once by `Dump` and `Load`.
const COPY: u64 = 16 << 20;
/// Most ranges in `Paused`, to fit one packet.
const RANGES: usize = 1024;

/// A guest connection. The bytes in it are not trusted.
struct Guest {
    stream: TcpStream,
    input: Vec<u8>,
    /// Where the first unexecuted request starts in `input`.
    at: usize,
    output: Vec<u8>,
}

impl Guest {
    fn new(fd: OwnedFd) -> Result<Self> {
        let stream = TcpStream::from(fd);
        stream.peer_addr()?; // a connected socket, not any descriptor
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        Ok(Guest {
            stream,
            input: Vec::new(),
            at: 0,
            output: Vec::new(),
        })
    }

    /// Where in `input` the next whole request is.
    fn frame(&self) -> Result<Option<std::ops::Range<usize>>> {
        let Some(len) = self.input[self.at..].first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_le_bytes(*len) as usize;
        if len > MAX_MSG {
            return Err(Error::new(ErrorKind::InvalidData, "a frame is too long"));
        }
        let start = self.at + 4;
        Ok((start + len <= self.input.len()).then_some(start..start + len))
    }

    /// Take what has arrived. The buffer grows with it, not with the length a
    /// frame claims to have.
    fn fill(&mut self) -> Result<()> {
        self.input.drain(..self.at);
        self.at = 0;
        if self.input.is_empty() {
            self.input.shrink_to(READ);
        }
        self.input.reserve(READ / 16);
        match (&self.stream)
            .take(READ as u64)
            .read_to_end(&mut self.input)
        {
            Ok(0) => Err(ErrorKind::UnexpectedEof.into()),
            Err(e) if e.kind() != ErrorKind::WouldBlock => Err(e),
            _ => Ok(()),
        }
    }

    fn reply(&mut self, payload: &[u8]) {
        let len = (payload.len() as u32).to_le_bytes();
        self.output.extend_from_slice(&len);
        self.output.extend_from_slice(payload);
    }

    fn flush(&mut self) -> Result<()> {
        let mut done = 0;
        let result = loop {
            match self.stream.write(&self.output[done..]) {
                Ok(0) => break Ok(()),
                Ok(n) => done += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break Ok(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        self.output.drain(..done);
        self.output.shrink_to(READ);
        result
    }
}

struct Executor {
    socket: PathBuf,
    control: Option<OwnedFd>,
    reconnect: Instant,
    backend: Box<dyn Backend>,
    driver: String,
    quota: u64,
    session: Session,
    /// The session's name, once it has one: from the first `Attach` or from
    /// `Restore`.
    token: Option<[u8; 16]>,
    guest: Option<Guest>,
    paused: bool,
}

impl Executor {
    fn run(mut self) -> ! {
        loop {
            if self.control.is_none() && Instant::now() >= self.reconnect {
                self.connect();
            }
            self.wait();
            if let Some(guest) = &mut self.guest {
                let backend = &mut *self.backend;
                if let Err(e) = step(guest, &mut self.session, backend, self.paused) {
                    if e.kind() != ErrorKind::UnexpectedEof {
                        eprintln!("executor: guest connection: {e}");
                    }
                    self.guest = None; // the session stays
                }
            }
        }
    }

    /// Sleep until there is something to do, and hear `gpud` first.
    fn wait(&mut self) {
        // Unread input of a paused guest must not wake the loop.
        let (mut events, mut timeout) = (0, -1);
        match &self.guest {
            Some(guest) if !guest.output.is_empty() => events = libc::POLLOUT,
            Some(guest) if !self.paused => match guest.frame() {
                Ok(None) => events = libc::POLLIN,
                _ => timeout = 0,
            },
            _ => {}
        }
        if self.control.is_none() && timeout != 0 {
            let left = self.reconnect.saturating_duration_since(Instant::now());
            timeout = left.as_millis() as i32 + 1;
        }
        let guest = self.guest.as_ref().filter(|_| events != 0);
        let entry = |fd: Option<i32>, events| libc::pollfd {
            fd: fd.unwrap_or(-1),
            events,
            revents: 0,
        };
        let mut fds = [
            entry(self.control.as_ref().map(|c| c.as_raw_fd()), libc::POLLIN),
            entry(guest.map(|g| g.stream.as_raw_fd()), events),
        ];
        // SAFETY: two valid entries; -1 is skipped by the kernel. An
        // interrupted call reports nothing, and the loop comes back.
        let woken = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        if woken > 0 && fds[0].revents != 0 {
            if let Err(e) = self.hear() {
                eprintln!("executor: lost gpud: {e}");
                self.control = None;
                self.reconnect = Instant::now() + RECONNECT;
            }
        }
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        let info = |token: &[u8; 16]| SessionInfo {
            token: hex(token),
            executed: self.session.executed(),
        };
        self.token.iter().map(info).collect()
    }

    fn connect(&mut self) {
        self.reconnect = Instant::now() + RECONNECT;
        let gpu_uuid = self.backend.device_get_uuid(0).map(|uuid| hex(&uuid));
        let ready = Message::Ready {
            gpu_uuid: gpu_uuid.unwrap_or_default(),
            driver: self.driver.clone(),
            arena_base: ARENA_BASE,
            arena_len: ARENA_LEN,
            sessions: self.sessions(),
        };
        self.control = control::connect(&self.socket)
            .and_then(|socket| {
                control::send(&socket, &ready, self.backend.arena_fd())?;
                Ok(socket)
            })
            .ok();
    }

    /// Carry out one message of `gpud`. An error is about the connection.
    fn hear(&mut self) -> Result<()> {
        let Some(socket) = &self.control else {
            return Ok(());
        };
        let (message, fd) = control::receive(socket)?.ok_or(ErrorKind::UnexpectedEof)?;
        let file = fd.map(File::from);
        let builds = matches!(message, Message::Restore { .. } | Message::Load)
            && self.expect_fresh().is_ok();
        let outcome = match (message, file) {
            (Message::Resume, _) => {
                self.paused = false;
                return Ok(());
            }
            (Message::Pause { deadline_ms }, _) => self.pause(deadline_ms),
            (
                Message::Attach {
                    token,
                    sent,
                    received,
                },
                Some(file),
            ) => self.attach(&token, sent, received, file.into()),
            (Message::Restore { sessions }, Some(file)) => self.restore(&sessions, &file),
            (Message::Dump, Some(file)) => self.dump(&file),
            (Message::Load, Some(file)) => self.load(&file),
            _ => return Err(Error::new(ErrorKind::InvalidData, "not for an executor")),
        };
        let (answer, file) = outcome.unwrap_or_else(|why| {
            eprintln!("executor: {why}");
            (Message::Failed { why }, None)
        });
        let failed = matches!(answer, Message::Failed { .. });
        if let Some(socket) = &self.control {
            control::send(socket, &answer, file.as_ref().map(|f| f.as_fd()))?;
        }
        if failed && builds {
            std::process::exit(1); // half a session is worse than none
        }
        Ok(())
    }

    /// Give the session a new connection. The order matters: a request left in
    /// the old one must never run, because the guest is going to repeat it.
    fn attach(&mut self, token: &str, sent: u64, received: u64, fd: OwnedFd) -> Outcome {
        let token = parse_token(token)?;
        if self.token.is_some_and(|own| own != token) {
            return Err("this executor holds another session".into());
        }
        self.guest = None;
        let executed = self.session.executed();
        if !(received..=sent).contains(&executed) {
            return Err(format!(
                "the guest sent {sent} requests and has replies up to {received}, \
                 this session executed {executed}"
            ));
        }
        let mut guest = Guest::new(fd).map_err(|e| format!("the guest's connection: {e}"))?;
        guest.output = [
            &b"UVX1\x01\0\0\0"[..], // version 1
            &[0; 8],                // status 0
            &token,
            &executed.to_le_bytes(),
        ]
        .concat();
        if received < executed {
            let reply = self.session.last_reply(&mut *self.backend);
            if let Some(reply) = reply.map_err(|e| e.to_string())? {
                guest.reply(&reply);
            }
        }
        self.token = Some(token);
        self.guest = Some(guest);
        Ok((Message::Attached { executed }, None))
    }

    fn pause(&mut self, deadline_ms: u64) -> Outcome {
        let wait = Duration::from_millis(deadline_ms.min(600_000));
        let backend = &mut *self.backend;
        self.session.quiesce(backend, Instant::now() + wait)?;
        let catalog = memfd()?;
        self.session.save(backend, &catalog)?;
        let arena = backend.arena().ok_or("this backend has no arena")?;
        let ranges = arena.blocks(RANGES);
        self.paused = true;
        let sessions = self.sessions();
        Ok((Message::Paused { sessions, ranges }, Some(catalog)))
    }

    /// `Load` and `Restore` build a session, so there must be none.
    fn expect_fresh(&self) -> std::result::Result<(), String> {
        let used = self.token.is_some() || self.session.executed() > 0;
        (!used)
            .then_some(())
            .ok_or("this executor already holds a session".into())
    }

    fn restore(&mut self, sessions: &[SessionInfo], catalog: &File) -> Outcome {
        self.expect_fresh()?;
        let [wanted] = sessions else {
            return Err("an executor holds exactly one session".into());
        };
        let token = parse_token(&wanted.token)?;
        self.session = Session::restore(&mut *self.backend, catalog, self.quota)?;
        if self.session.executed() != wanted.executed {
            return Err("the catalog is of another moment than the session".into());
        }
        self.token = Some(token);
        Ok((Message::Restored, None))
    }

    /// Copy live memory to `file`, each byte at its offset in the arena.
    fn dump(&mut self, file: &File) -> Outcome {
        if !self.paused {
            return Err("Dump without Pause".into());
        }
        let arena = self.backend.arena().ok_or("this backend has no arena")?;
        let live = arena.live();
        file.set_len(ARENA_LEN).map_err(|e| e.to_string())?;
        for (address, bytes) in live {
            each_part(address - ARENA_BASE, bytes, |offset, part| {
                let read = self.backend.arena_read(offset, part);
                read.map_err(|code| format!("reading the arena: CUDA error {code}"))?;
                file.write_all_at(part, offset).map_err(|e| e.to_string())
            })?;
        }
        Ok((Message::Dumped, None))
    }

    fn load(&mut self, file: &File) -> Outcome {
        self.expect_fresh()?;
        if file.metadata().map_err(|e| e.to_string())?.len() > ARENA_LEN {
            return Err("the file is longer than the arena".into());
        }
        let seek = |from: u64, what| {
            // SAFETY: plain call on a descriptor `file` keeps open.
            let at = unsafe { libc::lseek(file.as_raw_fd(), from as i64, what) };
            u64::try_from(at).map_err(|_| Error::last_os_error())
        };
        let mut end = 0;
        loop {
            let start = match seek(end, libc::SEEK_DATA) {
                Ok(start) => start,
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => break, // no more data
                Err(e) => return Err(e.to_string()),
            };
            end = seek(start, libc::SEEK_HOLE).map_err(|e| e.to_string())?;
            each_part(start, end - start, |offset, part| {
                file.read_exact_at(part, offset)
                    .map_err(|e| e.to_string())?;
                let written = self.backend.arena_write(offset, part);
                written.map_err(|code| format!("writing the arena: CUDA error {code}"))
            })?;
        }
        Ok((Message::Loaded, None))
    }
}

/// The answer to `gpud` with the descriptor beside it, or why there is none.
type Outcome = std::result::Result<(Message, Option<File>), String>;

/// Move the guest's connection on by one step. It never waits. A request is
/// only started once the reply before it is out of the way.
fn step(
    guest: &mut Guest,
    session: &mut Session,
    backend: &mut dyn Backend,
    paused: bool,
) -> Result<()> {
    if !guest.output.is_empty() {
        return guest.flush();
    }
    if paused {
        return Ok(());
    }
    let Some(frame) = guest.frame()? else {
        return guest.fill();
    };
    let reply = session.execute(backend, &guest.input[frame.clone()])?;
    guest.at = frame.end;
    if let Some(reply) = reply {
        guest.reply(&reply);
        guest.flush()?;
    }
    Ok(())
}

/// Call `copy` with the offset of every part of a range and a buffer for it.
fn each_part(
    start: u64,
    bytes: u64,
    mut copy: impl FnMut(u64, &mut [u8]) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let mut buffer = vec![0; bytes.min(COPY) as usize];
    let mut done = 0;
    while done < bytes {
        let part = (bytes - done).min(COPY);
        copy(start + done, &mut buffer[..part as usize])?;
        done += part;
    }
    Ok(())
}

fn hex(bytes: &[u8; 16]) -> String {
    format!("{:032x}", u128::from_be_bytes(*bytes))
}

fn parse_token(token: &str) -> std::result::Result<[u8; 16], String> {
    let digits = token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit());
    let token = u128::from_str_radix(token, 16).ok().filter(|_| digits);
    token.map(u128::to_be_bytes).ok_or("a bad token".into())
}

fn memfd() -> std::result::Result<File, String> {
    // SAFETY: a new descriptor, owned from here on.
    unsafe {
        match libc::memfd_create(c"uvm-virtax-catalog".as_ptr(), libc::MFD_CLOEXEC) {
            -1 => Err(format!("memfd_create: {}", Error::last_os_error())),
            fd => Ok(File::from_raw_fd(fd)),
        }
    }
}

/// The device memory and the driver version `Ready` reports.
fn open(kind: &str, quota: u64) -> std::result::Result<(Box<dyn Backend>, String), String> {
    match kind {
        "cpu" => {
            let backend = CpuBackend::with_arena(ARENA_BASE, ARENA_LEN, quota);
            let backend = backend.map_err(|e| format!("the arena: {e}"))?;
            Ok((Box::new(backend), kind.into()))
        }
        "gpu" => {
            // Lazy loading would make the addresses of module variables depend
            // on which function was asked for first.
            std::env::set_var("CUDA_MODULE_LOADING", "EAGER");
            let mut backend = GpuBackend::load()?;
            steer::steered(|| backend.open_arena(ARENA_BASE, ARENA_LEN, quota))?;
            if backend.arena_fd().is_none() {
                eprintln!("executor: no UVM_COW_QUERY here, memory can only be copied");
            }
            let driver = std::fs::read_to_string("/sys/module/nvidia/version");
            let driver = driver.map_err(|e| format!("/sys/module/nvidia/version: {e}"))?;
            Ok((Box::new(backend), driver.trim().into()))
        }
        _ => Err(format!("no backend {kind:?}")),
    }
}

/// Start over without address randomization. libcuda keeps the modules'
/// variables where its own `mmap` lands, and a restored session needs them
/// where they were: kernels may have stored their addresses.
fn fixed_addresses() {
    // SAFETY: plain calls; 0xffffffff only asks.
    let now = unsafe { libc::personality(0xffff_ffff) };
    let fixed = now | libc::ADDR_NO_RANDOMIZE;
    if now == fixed && now != -1 {
        return;
    }
    // SAFETY: as above.
    let why = if now == -1 || unsafe { libc::personality(fixed as libc::c_ulong) } == -1 {
        Error::last_os_error()
    } else {
        std::process::Command::new("/proc/self/exe")
            .args(std::env::args_os().skip(1))
            .exec()
    };
    // Not fatal: a session whose variables did move is refused by `restore`.
    eprintln!("executor: addresses stay random: {why}");
}

fn main() {
    fixed_addresses();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match &args[..] {
        [socket, kind, quota] => quota.parse::<u64>().ok().map(|quota| (socket, kind, quota)),
        _ => None,
    };
    let Some((socket, kind, quota)) = parsed else {
        eprintln!("usage: uvm-virtax-executor <gpud socket> cpu|gpu <quota in bytes>");
        std::process::exit(2);
    };
    // SAFETY: plain call; a taken-over executor must not gain rights by exec.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        panic!("PR_SET_NO_NEW_PRIVS: {}", Error::last_os_error());
    }
    let (backend, driver) = open(kind, quota).unwrap_or_else(|why| {
        eprintln!("executor: {why}");
        std::process::exit(1);
    });
    Executor {
        socket: socket.into(),
        control: None,
        reconnect: Instant::now(),
        backend,
        driver,
        quota,
        session: Session::new(quota),
        token: None,
        guest: None,
        paused: false,
    }
    .run()
}
