//! Real executor processes. The test plays `gpud` (the control socket) and the
//! shim (a counting client with a journal). `UVX_BACKEND=gpu` runs the same on
//! an NVIDIA GPU, then with `--test-threads=1`.

#[path = "../src/control.rs"]
#[allow(dead_code)]
mod control;
/// `gpud`'s side of the shared device memory.
#[path = "../../gpud/src/uvm.rs"]
mod uvm;

use control::{Message, SessionInfo};
use smolvm_cuda::proto::{decode_response, encode_request, read_msg, write_msg};
use smolvm_cuda::proto::{Op, Request, Response, FENCE_OP, QUIET_PREFIX};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const TOKEN: [u8; 16] = [0x5a; 16];
const BASE: u64 = 1 << 44;
const MB: u64 = 1 << 20;
const QUOTA: u64 = 256 * MB;
/// Loading cuBLAS from a cold disk is the slowest thing here.
const PATIENCE: Duration = Duration::from_secs(60);

fn gpu() -> bool {
    std::env::var("UVX_BACKEND").is_ok_and(|backend| backend == "gpu")
}

fn hex(token: [u8; 16]) -> String {
    format!("{:032x}", u128::from_be_bytes(token))
}

fn memfd() -> File {
    // SAFETY: a new descriptor.
    unsafe { File::from_raw_fd(libc::memfd_create(c"test".as_ptr(), libc::MFD_CLOEXEC)) }
}

fn wait_readable(fd: &impl AsRawFd) {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid entry.
    let ready = unsafe { libc::poll(&mut poll, 1, PATIENCE.as_millis() as i32) };
    assert_eq!(ready, 1, "nothing came");
}

// ---- gpud -------------------------------------------------------------------

/// One executor process with `gpud`'s side of its socket.
struct Executor {
    child: Child,
    path: PathBuf,
    listener: OwnedFd,
    socket: OwnedFd,
    ready: Message,
    /// Its arena for `UVM_COW_CLONE`, on a GPU with the patched module.
    uvm: Option<OwnedFd>,
}

impl Drop for Executor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.path);
    }
}

fn accept(listener: &OwnedFd) -> (OwnedFd, Message, Option<OwnedFd>) {
    wait_readable(listener);
    // SAFETY: accept returns a new descriptor.
    let socket = unsafe {
        let fd = libc::accept(
            listener.as_raw_fd(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        assert!(fd >= 0);
        OwnedFd::from_raw_fd(fd)
    };
    wait_readable(&socket);
    let (ready, uvm) = control::receive(&socket).unwrap().unwrap();
    (socket, ready, uvm)
}

impl Executor {
    fn start() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "uvx-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        let listener = control::listen(&path).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_uvm-virtax-executor"))
            .arg(&path)
            .args([if gpu() { "gpu" } else { "cpu" }, &QUOTA.to_string()])
            .spawn()
            .unwrap();
        let (socket, ready, uvm) = accept(&listener);
        Executor {
            child,
            path,
            listener,
            socket,
            ready,
            uvm,
        }
    }

    fn tell(&self, message: Message, fd: Option<BorrowedFd>) {
        control::send(&self.socket, &message, fd).unwrap();
    }

    fn ask(&self, message: Message, fd: Option<BorrowedFd>) -> (Message, Option<OwnedFd>) {
        self.tell(message, fd);
        wait_readable(&self.socket);
        control::receive(&self.socket).unwrap().unwrap()
    }

    fn refused(&self, message: Message, fd: Option<BorrowedFd>) -> String {
        match self.ask(message, fd) {
            (Message::Failed { why }, None) => why,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// Pause, and return K, the ranges and the catalog.
    fn pause(&self) -> (u64, Vec<(u64, u64)>, File) {
        match self.ask(Message::Pause { deadline_ms: 1000 }, None) {
            (Message::Paused { sessions, ranges }, Some(catalog)) => {
                assert_eq!(sessions[0].token, hex(TOKEN));
                (sessions[0].executed, ranges, catalog.into())
            }
            other => panic!("not paused: {other:?}"),
        }
    }

    /// Pause exactly after request `k`, which must be on its way.
    fn pause_at(&self, k: u64) -> (Vec<(u64, u64)>, File) {
        let end = Instant::now() + PATIENCE;
        loop {
            let (executed, ranges, catalog) = self.pause();
            if executed == k {
                return (ranges, catalog);
            }
            assert!(executed < k && Instant::now() < end, "{executed}, not {k}");
            self.tell(Message::Resume, None);
            std::thread::yield_now();
        }
    }

    fn dump(&self) -> File {
        let layer = memfd();
        let (answer, _) = self.ask(Message::Dump, Some(layer.as_fd()));
        assert_eq!(answer, Message::Dumped);
        layer
    }

    /// Another process with the given memory and session.
    fn fork(layer: &File, catalog: &File, executed: u64) -> Self {
        let clone = Executor::start();
        let (answer, _) = clone.ask(Message::Load, Some(layer.as_fd()));
        assert_eq!(answer, Message::Loaded);
        let (answer, _) = clone.ask(restore(executed), Some(catalog.as_fd()));
        assert_eq!(answer, Message::Restored);
        clone
    }
}

fn restore(executed: u64) -> Message {
    let token = hex(TOKEN);
    Message::Restore {
        sessions: vec![SessionInfo { token, executed }],
    }
}

// ---- shim -------------------------------------------------------------------

/// The guest's side of a session: what a RAM snapshot would hold.
#[derive(Clone, Default)]
struct Shim {
    /// N and M of the consistency rule.
    sent: u64,
    received: u64,
    /// Requests M+1 … N.
    journal: Vec<Vec<u8>>,
}

fn is_quiet(frame: &[u8]) -> bool {
    frame[0] == QUIET_PREFIX
}

fn quiet(request: &Request) -> Vec<u8> {
    [&[QUIET_PREFIX], &encode_request(request)[..]].concat()
}

/// A connected pair: the guest's end and `gpud`'s.
fn tcp() -> (TcpStream, OwnedFd) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let guest = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    guest.set_read_timeout(Some(PATIENCE)).unwrap();
    guest.set_nodelay(true).unwrap();
    (guest, listener.accept().unwrap().0.into())
}

impl Shim {
    fn attach(&self) -> Message {
        Message::Attach {
            token: hex(TOKEN),
            sent: self.sent,
            received: self.received,
        }
    }

    /// Connect to `executor`, repeat what it has not executed, and return the
    /// connection with K.
    fn connect(&self, executor: &Executor) -> (TcpStream, u64) {
        let (mut stream, end) = tcp();
        let (answer, _) = executor.ask(self.attach(), Some(end.as_fd()));
        drop(end);
        let mut welcome = [0; 40];
        stream.read_exact(&mut welcome).unwrap();
        assert_eq!(welcome[..16], *b"UVX1\x01\0\0\0\0\0\0\0\0\0\0\0");
        assert_eq!(welcome[16..32], TOKEN);
        let k = u64::from_le_bytes(welcome[32..].try_into().unwrap());
        assert_eq!(answer, Message::Attached { executed: k });
        assert!(self.received <= k && k <= self.sent);
        for frame in &self.journal[(k - self.received) as usize..] {
            write_msg(&mut stream, frame).unwrap();
        }
        (stream, k)
    }

    fn note(&mut self, frame: &[u8]) {
        self.sent += 1;
        self.journal.push(frame.to_vec());
    }

    fn receive(&mut self, stream: &mut TcpStream) -> Vec<u8> {
        let reply = read_msg(stream).unwrap().expect("a reply");
        self.received = self.sent;
        self.journal.clear();
        reply
    }

    fn call(&mut self, stream: &mut TcpStream, frame: &[u8]) -> Option<Vec<u8>> {
        self.note(frame);
        write_msg(stream, frame).unwrap();
        (!is_quiet(frame)).then(|| self.receive(stream))
    }

    fn request(&mut self, stream: &mut TcpStream, request: &Request) -> (i32, Response) {
        let frame = encode_request(request);
        let reply = self.call(stream, &frame).unwrap();
        let op = Op::from_u8(frame[0]).unwrap();
        decode_response(op, &reply).unwrap()
    }

    fn number(&mut self, stream: &mut TcpStream, request: &Request) -> u64 {
        match self.request(stream, request) {
            (0, Response::Handle(n) | Response::Dptr(n)) => n,
            other => panic!("{request:?}: {other:?}"),
        }
    }

    fn read(&mut self, stream: &mut TcpStream, dptr: u64, bytes: u64) -> Vec<u8> {
        match self.request(stream, &dtoh(dptr, bytes)) {
            (0, Response::Data(data)) => data,
            other => panic!("reading {dptr:#x}: {other:?}"),
        }
    }
}

/// A module with `vecadd` and the given variables, which are the only part the
/// CPU emulation reads.
fn image(variables: &[(&str, u32)]) -> Request {
    let mut ptx = ".version 7.0\n.target sm_75\n.address_size 64\n".to_string();
    for (name, bytes) in variables {
        ptx += &format!(".visible .global .align 8 .b8 {name}[{bytes}];\n");
    }
    ptx += "
.visible .entry vecadd(.param .u64 a, .param .u64 b, .param .u64 c, .param .u32 n) {
    .reg .u64 %a, %b, %c, %o;
    .reg .u32 %i, %n;
    .reg .f32 %x, %y;
    .reg .pred %done;
    ld.param.u32 %n, [n];
    mov.u32 %i, %tid.x;
    setp.ge.u32 %done, %i, %n;
    @%done ret;
    ld.param.u64 %a, [a];
    ld.param.u64 %b, [b];
    ld.param.u64 %c, [c];
    mul.wide.u32 %o, %i, 4;
    add.u64 %a, %a, %o;
    add.u64 %b, %b, %o;
    add.u64 %c, %c, %o;
    ld.global.f32 %x, [%a];
    ld.global.f32 %y, [%b];
    add.f32 %x, %x, %y;
    st.global.f32 [%c], %x;
    ret;
}
";
    let image = ptx.into_bytes();
    Request::ModuleLoadData { image }
}

fn floats(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn htod(dptr: u64, data: Vec<u8>) -> Request {
    let stream = 0;
    Request::MemcpyHtoD { dptr, stream, data }
}

fn dtoh(dptr: u64, bytes: u64) -> Request {
    let stream = 0;
    Request::MemcpyDtoH {
        dptr,
        bytes,
        stream,
    }
}

/// `a += b` over four floats: executed twice or never, it shows.
fn accumulate(function: u64, stream: u64, a: u64, b: u64) -> Request {
    let pointers = [a, b, a].map(|p| p.to_le_bytes().to_vec());
    Request::LaunchKernel {
        function,
        grid: [1; 3],
        block: [4, 1, 1],
        shared_bytes: 0,
        stream,
        params: [&pointers[..], &[4u32.to_le_bytes().to_vec()]].concat(),
    }
}

fn lib(lib: u8, func: u16, args: &[u64]) -> Request {
    let args = args.iter().flat_map(|a| a.to_le_bytes()).collect();
    Request::LibCall { lib, func, args }
}

/// A session with something of every kind in it, as `(request, reply)`: run
/// once, then every run must give the same replies.
fn program() -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let executor = Executor::start();
    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    let mut done = Vec::new();
    let mut run = |frame: Vec<u8>| {
        let reply = shim.call(&mut stream, &frame);
        done.push((frame, reply.clone()));
        reply.unwrap_or_default()
    };
    // Status, then the number; a blob has its length between them.
    let at = |reply: Vec<u8>, at: usize| {
        assert_eq!(reply[..4], [0; 4], "{reply:?}");
        u64::from_le_bytes(reply[at..at + 8].try_into().unwrap())
    };
    let number = |reply| at(reply, 4);
    let sync = |request: Request| encode_request(&request);

    run(sync(Request::PrimaryCtxRetain { device: 0 }));
    let module = number(run(sync(image(&[("counter", 8), ("table", 100)]))));
    let name = "vecadd".to_string();
    let add = number(run(sync(Request::ModuleGetFunction { module, name })));
    let stream1 = number(run(sync(Request::StreamCreate { flags: 0 })));
    let event = number(run(sync(Request::EventCreate { flags: 0 })));
    let a = number(run(sync(Request::MemAlloc { bytes: 16 })));
    let b = number(run(sync(Request::MemAlloc { bytes: 3 * MB })));
    let inside = b + 2 * MB + 64;
    run(quiet(&htod(a, floats(&[1.; 4]))));
    run(quiet(&htod(inside, floats(&[1., 2., 3., 4.]))));
    run(quiet(&accumulate(add, 0, a, inside)));
    run(quiet(&accumulate(add, stream1, a, inside)));
    run(vec![FENCE_OP]);
    run(sync(dtoh(a, 16)));
    let name = "counter".to_string();
    let global = at(run(sync(Request::ModuleGetGlobal { module, name })), 12);
    run(quiet(&htod(global, vec![7; 8])));
    run(quiet(&accumulate(add, stream1, a, inside)));
    // Longer than an executor keeps, so a lost one is read again.
    run(sync(dtoh(b + 2 * MB, 100_000)));
    // cuBLAS: create, SetStream, SetMathMode; then ask for both.
    let blas = (1 << 63) | 5;
    run(quiet(&lib(1, 0, &[blas])));
    run(quiet(&lib(1, 7, &[blas, stream1])));
    run(quiet(&lib(1, 9, &[blas, 1])));
    run(quiet(&Request::EventRecord {
        event,
        stream: stream1,
    }));
    run(sync(lib(1, 36, &[blas])));
    run(sync(lib(1, 10, &[blas])));
    // cuBLASLt: a context, which has no id of the guest's, and a descriptor
    // (32F, 32F) with one, used on both sides of many cuts.
    let light = at(run(sync(lib(4, 11, &[]))), 16);
    let descriptor = (1 << 63) | 6;
    run(quiet(&lib(4, 0, &[4, descriptor])));
    let transpose = [&descriptor.to_le_bytes()[..], &[3, 0, 0, 0, 1, 0, 0, 0]].concat();
    let set = Request::LibCall {
        lib: 4,
        func: 2,
        args: transpose,
    };
    run(sync(set.clone()));
    // A quiet failure holds everything back until the fence reports it.
    run(quiet(&Request::MemFree { dptr: 1 }));
    run(quiet(&accumulate(add, 0, a, inside)));
    assert_eq!(run(vec![FENCE_OP]), 1i32.to_le_bytes());
    run(quiet(&Request::MemFree { dptr: b }));
    let c = number(run(sync(Request::MemAlloc { bytes: 5 * MB })));
    assert_eq!(c, b, "the first range that fits");
    run(quiet(&accumulate(add, 0, a, a)));
    run(quiet(&Request::EventSynchronize { event }));
    run(sync(Request::EventQuery { event }));
    run(sync(dtoh(global, 8)));
    run(sync(set));
    run(sync(lib(4, 1, &[descriptor])));
    run(sync(lib(4, 12, &[light])));
    let end = run(sync(dtoh(a, 16)));
    assert_eq!(end[12..], floats(&[8., 14., 20., 26.])); // 2 * (1 + 3 * i)
    done
}

/// Run the rest of the program from what the guest remembers, and compare.
fn finish(mut shim: Shim, executor: &Executor, program: &[(Vec<u8>, Option<Vec<u8>>)]) {
    let (mut stream, _) = shim.connect(executor);
    let last = shim.sent as usize;
    // The reply the guest was still waiting for, if any.
    if shim.sent > shim.received && !is_quiet(&program[last - 1].0) {
        let reply = Some(shim.receive(&mut stream));
        assert!(reply == program[last - 1].1, "the repeated reply differs");
    }
    for (at, (frame, expected)) in program.iter().enumerate().skip(last) {
        let reply = shim.call(&mut stream, frame);
        assert!(reply == *expected, "request {} differs", at + 1);
    }
}

// ---- tests ------------------------------------------------------------------

/// Cut the connection after every request, in every way the rule allows: with
/// requests lost on the way (N > K) and with the reply lost (M < K). Then both
/// the same executor and a copy of it must finish the program.
#[test]
fn a_cut_anywhere_loses_and_repeats_nothing() {
    let program = program();
    let mut cuts = 0;
    for k in 0..=program.len() {
        // A guest goes on past K only up to the next request with a reply.
        let ahead = program[k..].iter().take_while(|(f, _)| is_quiet(f)).count();
        for n in k..=(k + ahead + 1).min(program.len()) {
            // Request K had a reply: cut before the guest got it, or after.
            let replied = k > 0 && !is_quiet(&program[k - 1].0);
            for lost in [false, true] {
                if lost && (!replied || n > k) {
                    continue;
                }
                cuts += 1;
                if gpu() && cuts % 5 != 0 {
                    continue; // starting a process there takes a second
                }
                let executor = Executor::start();
                let mut shim = Shim::default();
                let (mut stream, _) = shim.connect(&executor);
                for (at, (frame, _)) in program[..k].iter().enumerate() {
                    if lost && at + 1 == k {
                        shim.note(frame);
                        write_msg(&mut stream, frame).unwrap();
                    } else {
                        shim.call(&mut stream, frame);
                    }
                }
                // The rest left the guest and never arrived, but for a piece.
                for (at, (frame, _)) in program[k..n].iter().enumerate() {
                    shim.note(frame);
                    if at == 0 {
                        let mut wire = Vec::new();
                        write_msg(&mut wire, frame).unwrap();
                        stream.write_all(&wire[..1 + wire.len() / 2]).unwrap();
                    }
                }
                if k == 0 {
                    // Nothing to snapshot yet; the attach is what is tested.
                    finish(shim, &executor, &program);
                    continue;
                }
                let (_, catalog) = executor.pause_at(k as u64);
                let layer = executor.dump();
                let copy = Executor::fork(&layer, &catalog, k as u64);
                finish(shim.clone(), &copy, &program);
                executor.tell(Message::Resume, None);
                finish(shim, &executor, &program);
            }
        }
    }
    assert!(cuts > 2 * program.len(), "only {cuts}");
}

#[test]
fn only_m_le_k_le_n_is_accepted() {
    let executor = Executor::start();
    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    for _ in 0..3 {
        assert_eq!(shim.request(&mut stream, &Request::DeviceGetCount).0, 0);
    }
    for received in 0..=5 {
        for sent in 0..=5 {
            let shim = Shim {
                sent,
                received,
                ..Shim::default()
            };
            let (_guest, end) = tcp();
            let (answer, _) = executor.ask(shim.attach(), Some(end.as_fd()));
            let accepted = answer == Message::Attached { executed: 3 };
            assert_eq!(
                accepted,
                received <= 3 && 3 <= sent,
                "M={received} N={sent}"
            );
        }
    }
    let attach = Message::Attach {
        token: hex([1; 16]),
        sent: 3,
        received: 3,
    };
    let why = executor.refused(attach, Some(tcp().1.as_fd()));
    assert!(why.contains("another session"));
}

/// Requests the guest has written to the old connection, but the executor has
/// not read, must not run: the guest repeats them on the new one.
#[test]
fn an_unread_old_connection_is_thrown_away() {
    let executor = Executor::start();
    let mut shim = Shim::default();
    let (mut old, _) = shim.connect(&executor);
    let (add, a, b) = accumulator(&mut shim, &mut old);
    executor.pause();
    let frame = quiet(&accumulate(add, 0, a, b));
    for _ in 0..100 {
        shim.call(&mut old, &frame);
    }
    // Attached while paused: it executes nothing until `Resume`.
    let (mut new, k) = shim.connect(&executor);
    assert_eq!(k, shim.sent - 100);
    assert_eq!(executor.pause().0, k);
    executor.tell(Message::Resume, None);
    assert_eq!(shim.read(&mut new, a, 16), floats(&[100.; 4]));
    let gone = old.read(&mut [0; 1]);
    assert!(matches!(gone, Ok(0)) || gone.unwrap_err().kind() == ErrorKind::ConnectionReset);
}

/// A kernel and two buffers for it: `a` zeros, `b` ones.
fn accumulator(shim: &mut Shim, stream: &mut TcpStream) -> (u64, u64, u64) {
    shim.number(stream, &Request::PrimaryCtxRetain { device: 0 });
    let module = shim.number(stream, &image(&[]));
    let name = "vecadd".into();
    let add = shim.number(stream, &Request::ModuleGetFunction { module, name });
    let a = shim.number(stream, &Request::MemAlloc { bytes: 16 });
    let b = shim.number(stream, &Request::MemAlloc { bytes: 16 });
    assert_eq!(shim.request(stream, &htod(a, floats(&[0.; 4]))).0, 0);
    assert_eq!(shim.request(stream, &htod(b, floats(&[1.; 4]))).0, 0);
    (add, a, b)
}

#[test]
fn a_pause_in_a_stream_of_requests_stops_between_two() {
    const COUNT: u64 = 20_000;
    let executor = Executor::start();
    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    let (add, a, b) = accumulator(&mut shim, &mut stream);
    let before = shim.sent;
    let frame = quiet(&accumulate(add, 0, a, b));
    let mut writer = stream.try_clone().unwrap();
    let copy = frame.clone();
    let writing = std::thread::spawn(move || {
        for _ in 0..COUNT {
            write_msg(&mut writer, &copy).unwrap();
        }
    });
    for _ in 0..COUNT {
        shim.note(&frame);
    }
    let mut last = 0;
    let mut middle = 0;
    while last < before + COUNT {
        let (k, ranges, _) = executor.pause();
        assert_eq!(executor.pause().0, k, "a paused session went on");
        assert_eq!(ranges, [(BASE, 2 * MB)]);
        let mut bytes = [0; 16];
        executor.dump().read_exact_at(&mut bytes, a - BASE).unwrap();
        assert_eq!(bytes[..], floats(&[(k - before) as f32; 4]));
        middle += u32::from(k > last && k < before + COUNT);
        last = k;
        executor.tell(Message::Resume, None);
        std::thread::sleep(Duration::from_millis(2));
    }
    writing.join().unwrap();
    assert!(middle > 0, "no pause fell inside the stream");
    assert_eq!(shim.read(&mut stream, a, 16), floats(&[COUNT as f32; 4]));
}

#[test]
fn a_copy_has_the_same_bytes_and_goes_its_own_way() {
    let executor = Executor::start();
    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    let (add, a, b) = accumulator(&mut shim, &mut stream);
    let big = shim.number(&mut stream, &Request::MemAlloc { bytes: 33 * MB + 5 });
    let pattern: Vec<u8> = (0..33 * MB + 5).map(|i| ((i * i) >> 7) as u8).collect();
    assert_eq!(shim.request(&mut stream, &htod(big, pattern.clone())).0, 0);
    // VMM: a hole of 2 MiB between two mappings.
    let (size, align) = (8 * MB, 0);
    let va = shim.number(&mut stream, &Request::MemAddressReserve { size, align });
    for (n, at) in [va, va + 4 * MB].into_iter().enumerate() {
        let handle = (3 << 62) | n as u64;
        let create = Request::MemCreateVh {
            size: 2 * MB,
            device: 0,
            handle_vh: handle,
        };
        let map = Request::MemMap {
            va: at,
            size: 2 * MB,
            offset: 0,
            handle,
        };
        assert_eq!(shim.request(&mut stream, &create).0, 0);
        assert_eq!(shim.request(&mut stream, &map).0, 0);
        let fill = Request::MemsetD8 {
            dptr: at,
            value: 9,
            bytes: 2 * MB,
        };
        assert_eq!(shim.request(&mut stream, &fill).0, 0);
    }
    let (k, ranges, catalog) = executor.pause();
    let covered = |at: u64| ranges.iter().any(|&(r, len)| r <= at && at < r + len);
    assert!([a, b, big, big + 33 * MB, va, va + 4 * MB].map(covered) == [true; 6]);
    assert!(!covered(va + 2 * MB) && !covered(va + 6 * MB));
    let layer = executor.dump();
    // Sparse: only live memory was written.
    assert!(layer.metadata().unwrap().blocks() * 512 < 40 * MB);

    let copy = Executor::fork(&layer, &catalog, k);
    let mut twin = shim.clone();
    let (mut other, _) = twin.connect(&copy);
    assert!(twin.read(&mut other, big, 33 * MB + 5) == pattern);
    assert_eq!(twin.read(&mut other, va + 6 * MB - 8, 8), [9; 8]);
    assert_eq!(twin.request(&mut other, &dtoh(va + 2 * MB - 4, 8)).0, 1);
    // The copy writes; the original does not see it.
    let frame = quiet(&accumulate(add, 0, a, b));
    twin.call(&mut other, &frame);
    assert_eq!(twin.read(&mut other, a, 16), floats(&[1.; 4]));
    executor.tell(Message::Resume, None);
    assert_eq!(shim.read(&mut stream, a, 16), floats(&[0.; 4]));
    // Both go on allocating from the same map.
    let next = Request::MemAlloc { bytes: 3 * MB };
    let place = shim.number(&mut stream, &next);
    assert_eq!(twin.number(&mut other, &next), place);
    // A handle that survived still works: unmap, release, free.
    let unmap = Request::MemUnmap { va, size: 2 * MB };
    assert_eq!(twin.request(&mut other, &unmap).0, 0);
    let release = Request::MemRelease { handle: 3 << 62 };
    assert_eq!(twin.request(&mut other, &release).0, 0);
    assert_eq!(
        twin.request(&mut other, &Request::MemFree { dptr: big }).0,
        0
    );
}

#[test]
fn foreign_addresses_and_too_much_memory_are_refused() {
    let executor = Executor::start();
    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    let (add, a, b) = accumulator(&mut shim, &mut stream);
    let freed = shim.number(&mut stream, &Request::MemAlloc { bytes: MB });
    let free = Request::MemFree { dptr: freed };
    assert_eq!(shim.request(&mut stream, &free).0, 0);
    assert_ne!(shim.request(&mut stream, &free).0, 0, "freed twice");
    for (at, len) in [
        (freed, 1),
        (a, 17),
        (a + 16, 1),
        (a - 1, 1),
        (BASE - 1, 2),
        (BASE + (64 << 30) - 1, 1),
        (BASE + (64 << 30), 8),
        (0, 1),
        (u64::MAX, 1),
        (u64::MAX - 3, 8),
        (0x7fff_0000_0000, 8),
    ] {
        let (dst, src, bytes) = (at, b, len);
        let copy_in = Request::MemcpyDtoD { dst, src, bytes };
        let (dst, src) = (b, at);
        let copy_out = Request::MemcpyDtoD { dst, src, bytes };
        let (dptr, value) = (at, 1);
        let fill = Request::MemsetD8 { dptr, value, bytes };
        for request in [
            dtoh(at, len),
            htod(at, vec![1; len as usize]),
            copy_in,
            copy_out,
            fill,
        ] {
            let status = shim.request(&mut stream, &request).0;
            assert_eq!(status, 1, "{at:#x}+{len}: {request:?}");
        }
    }
    if !gpu() {
        // A real kernel may touch all of the arena: it is the guest's own.
        let launch = accumulate(add, 0, a, freed);
        assert_eq!(shim.request(&mut stream, &launch).0, 1);
    }
    assert_eq!(shim.read(&mut stream, b, 16), floats(&[1.; 4]));

    let bytes = QUOTA - MB;
    let most = shim.number(&mut stream, &Request::MemAlloc { bytes });
    let more = Request::MemAlloc { bytes };
    assert_eq!(shim.request(&mut stream, &more).0, 2, "over the quota");
    let info = shim.request(&mut stream, &Request::MemGetInfo).1;
    // `a` and `b` take 64 KiB each.
    assert!(matches!(info, Response::Pair(free, QUOTA) if free == MB - 2 * (64 << 10)));
    // Freed in stream order: gone at once for the guest, and there again for
    // an allocation that needs it.
    let later = Request::MemFreeAsync {
        dptr: most,
        stream: 0,
    };
    assert_eq!(shim.request(&mut stream, &later).0, 0);
    assert_ne!(shim.request(&mut stream, &later).0, 0, "freed twice");
    assert_eq!(shim.number(&mut stream, &more), most);
    let free = Request::MemFree { dptr: most };
    assert_eq!(shim.request(&mut stream, &free).0, 0);
}

/// Neither may stop `gpud`: a guest that does not read its replies, one that
/// sends garbage, one that is gone.
#[test]
fn a_bad_guest_harms_only_its_connection() {
    let executor = Executor::start();
    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    shim.number(&mut stream, &Request::PrimaryCtxRetain { device: 0 });
    let big = shim.number(&mut stream, &Request::MemAlloc { bytes: 100 * MB });
    // More than the socket buffers take, never read.
    shim.note(&encode_request(&dtoh(big, 100 * MB)));
    write_msg(&mut stream, shim.journal.last().unwrap()).unwrap();
    executor.pause_at(3);
    executor.tell(Message::Resume, None);
    // The reply was too long to keep: it is read from memory again.
    let (mut stream, k) = shim.connect(&executor);
    assert_eq!(k, 3);
    assert_eq!(shim.receive(&mut stream).len() as u64, 12 + 100 * MB);

    for garbage in [&[0xff; 64][..], &[1, 0, 0, 0, 0xee], &[0; 4]] {
        let (mut stream, k) = shim.connect(&executor);
        assert_eq!(k, 3);
        stream.write_all(garbage).unwrap();
        let closed = stream.read(&mut [0; 1]);
        assert!(!matches!(closed, Ok(1..)), "{garbage:?} was answered");
    }
    let (mut stream, k) = shim.connect(&executor);
    assert_eq!(k, 3, "garbage is not a request");
    assert_eq!(shim.request(&mut stream, &Request::DeviceGetCount).0, 0);
}

#[test]
fn what_cannot_be_saved_or_restored_is_refused() {
    let executor = Executor::start();
    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    shim.number(&mut stream, &Request::PrimaryCtxRetain { device: 0 });
    let why = executor.refused(Message::Dump, Some(memfd().as_fd()));
    assert!(why.contains("without Pause"));

    let pool = Request::MemPoolCreate {
        alloc_type: 1,
        handle_types: 0,
        location_type: 1,
        location_id: 0,
        max_size: 0,
        usage: 0,
    };
    let pool = shim.number(&mut stream, &pool);
    let why = executor.refused(Message::Pause { deadline_ms: 9 }, None);
    assert!(why.contains("memory pools"), "{why}");
    // It is not paused then, and can be once the pool is gone.
    let destroy = Request::MemPoolDestroy { pool };
    assert_eq!(shim.request(&mut stream, &destroy).0, 0);

    // The second module's variable is where it is because of the first one.
    let mut modules = Vec::new();
    for name in ["first", "second"] {
        let module = shim.number(&mut stream, &image(&[(name, 8)]));
        let name = name.into();
        let find = Request::ModuleGetGlobal { module, name };
        assert_eq!(shim.request(&mut stream, &find).0, 0);
        modules.push(module);
    }
    let (k, _, good) = executor.pause();
    let layer = executor.dump();
    Executor::fork(&layer, &good, k);
    executor.tell(Message::Resume, None);
    let module = modules[0];
    assert_eq!(
        shim.request(&mut stream, &Request::ModuleUnload { module })
            .0,
        0
    );
    let (moved_k, _, moved) = executor.pause();

    let cut = memfd();
    let len = good.metadata().unwrap().len();
    let mut bytes = vec![0; len as usize - 1];
    good.read_exact_at(&mut bytes, 0).unwrap();
    cut.write_all_at(&bytes, 0).unwrap();
    for (catalog, k, reason) in [
        (&good, k + 1, "another moment"),
        (&cut, k, "truncated"),
        (&memfd(), k, "truncated"),
        (&layer, k, "not a catalog"),
    ] {
        refuses_to_restore(catalog, k, reason);
    }
    if !gpu() {
        // Where the driver puts it is the driver's business.
        refuses_to_restore(&moved, moved_k, "global second was 8 bytes at");
    }
    // A session that is there is not replaced, and not harmed.
    let why = executor.refused(restore(k), Some(good.as_fd()));
    assert!(why.contains("already holds"));
    executor.tell(Message::Resume, None);
    assert_eq!(shim.request(&mut stream, &Request::DeviceGetCount).0, 0);
}

fn refuses_to_restore(catalog: &File, k: u64, reason: &str) {
    let mut copy = Executor::start();
    let why = copy.refused(restore(k), Some(catalog.as_fd()));
    assert!(why.contains(reason), "{why}");
    // Half a session is never left to be used.
    assert_eq!(copy.child.wait().unwrap().code(), Some(1));
}

#[test]
fn an_executor_outlives_gpud() {
    let mut executor = Executor::start();
    let Message::Ready {
        arena_base,
        arena_len,
        sessions,
        ..
    } = &executor.ready
    else {
        panic!("{:?}", executor.ready);
    };
    assert_eq!((*arena_base, *arena_len), (BASE, 64 << 30));
    assert!(sessions.is_empty());
    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    executor.socket = File::open("/dev/null").unwrap().into();
    executor.listener = File::open("/dev/null").unwrap().into();
    std::fs::remove_file(&executor.path).unwrap();
    assert_eq!(shim.request(&mut stream, &Request::DeviceGetCount).0, 0);
    executor.listener = control::listen(&executor.path).unwrap();
    let (socket, ready, _) = accept(&executor.listener);
    executor.socket = socket;
    let expected = SessionInfo {
        token: hex(TOKEN),
        executed: 1,
    };
    assert!(matches!(ready, Message::Ready { sessions, .. } if sessions == [expected]));
    assert_eq!(executor.pause().0, 1);
}

/// Fork, sleep and wake with memory shared by the patched nvidia-uvm, which is
/// what `gpud` does with it.
#[test]
fn forks_share_device_memory_until_someone_writes() {
    const BIG: u64 = 128 * MB;
    let executor = Executor::start();
    let (Message::Ready { gpu_uuid, .. }, Some(source)) = (&executor.ready, &executor.uvm) else {
        eprintln!("skipped: needs a GPU with the patched nvidia-uvm");
        return;
    };
    let uuid = u128::from_str_radix(gpu_uuid, 16).unwrap().to_be_bytes();
    let gpud = uvm::Uvm::open(uuid).unwrap();
    let start = Executor::start;
    let wake =
        |executor: Executor, layer: &uvm::Layer, ranges: &[(u64, u64)], catalog: &File, k| {
            let clock = Instant::now();
            let to = executor.uvm.as_ref().unwrap().as_fd();
            for &(at, length) in ranges {
                layer.give(at - BASE, to, at, length).unwrap();
            }
            let given = clock.elapsed();
            let (answer, _) = executor.ask(restore(k), Some(catalog.as_fd()));
            assert_eq!(answer, Message::Restored);
            eprintln!(
                "  memory in {given:?}, session in {:?}",
                clock.elapsed() - given
            );
            executor
        };

    let mut shim = Shim::default();
    let (mut stream, _) = shim.connect(&executor);
    let (add, a, b) = accumulator(&mut shim, &mut stream);
    let big = shim.number(&mut stream, &Request::MemAlloc { bytes: BIG });
    let pattern: Vec<u8> = (0..BIG).map(|i| ((i * i) >> 9) as u8).collect();
    assert_eq!(shim.request(&mut stream, &htod(big, pattern.clone())).0, 0);
    let untouched = shim.number(&mut stream, &Request::MemAlloc { bytes: 32 * MB });

    // take
    let (k, ranges, catalog) = executor.pause();
    let layer = gpud.layer(64 << 30).unwrap();
    let take = |&(at, length): &(u64, u64)| {
        let taken = layer.take(at - BASE, source.as_fd(), at, length);
        taken.unwrap()
    };
    let shared: u64 = ranges.iter().map(take).sum();
    assert!((BIG..BIG + 8 * MB).contains(&shared), "{shared}");
    assert_eq!(layer.usage().unwrap().pinned, shared);
    let asleep = shim.clone();
    executor.tell(Message::Resume, None);

    // Four forks and their parent add another number of times to `a`.
    let mut forks: Vec<_> = (0..4)
        .map(|_| wake(start(), &layer, &ranges, &catalog, k))
        .collect();
    let mut twins: Vec<_> = forks.iter().map(|fork| (shim.clone(), fork)).collect();
    let mut streams: Vec<_> = twins
        .iter()
        .map(|(twin, fork)| twin.connect(fork).0)
        .collect();
    for (n, ((twin, _), stream)) in twins.iter_mut().zip(&mut streams).enumerate() {
        for _ in 0..=n {
            twin.call(stream, &quiet(&accumulate(add, 0, a, b)));
        }
        let fill = Request::MemsetD8 {
            dptr: big + 64 * MB,
            value: n as u8,
            bytes: 1,
        };
        assert_eq!(twin.request(stream, &fill).0, 0);
    }
    for (n, ((twin, fork), stream)) in twins.iter_mut().zip(&mut streams).enumerate() {
        assert_eq!(twin.read(stream, a, 16), floats(&[n as f32 + 1.; 4]));
        let mut expected = pattern.clone();
        expected[64 << 20] = n as u8;
        assert!(twin.read(stream, big, BIG) == expected, "fork {n}");
        // Its own: the block of `a` and `b` and the one with the byte.
        let arena = fork.uvm.as_ref().unwrap().as_fd();
        let usage = gpud.usage(arena, BASE, 64 << 30).unwrap();
        assert_eq!((usage.shared, usage.private), (shared - 4 * MB, 4 * MB));
        assert_eq!(twin.request(stream, &htod(untouched, vec![1; 8])).0, 0);
    }
    assert_eq!(shim.read(&mut stream, a, 16), floats(&[0.; 4]));
    assert!(shim.read(&mut stream, big, BIG) == pattern);
    drop((twins, streams));
    forks.truncate(1);

    // persist, and all processes gone
    let mut chunks = Vec::new();
    for &(at, length) in &ranges {
        let save = |offset, bytes: &[u8]| {
            chunks.push((offset, bytes.to_vec()));
            Ok(())
        };
        layer.read(at - BASE, length, save).unwrap();
    }
    assert_eq!(chunks.len() as u64 * uvm::BLOCK, shared);
    assert_eq!(layer.usage().unwrap().shared, shared);
    drop((executor, forks, layer));

    // wake, from the bytes alone
    let mut layer = gpud.layer(64 << 30).unwrap();
    for (offset, bytes) in &chunks {
        layer.write(*offset, bytes).unwrap();
    }
    let woken = wake(start(), &layer, &ranges, &catalog, k);
    let mut shim = asleep;
    let (mut stream, _) = shim.connect(&woken);
    assert!(shim.read(&mut stream, big, BIG) == pattern);
    shim.call(&mut stream, &quiet(&accumulate(add, 0, a, b)));
    assert_eq!(shim.read(&mut stream, a, 16), floats(&[1.; 4]));
}
