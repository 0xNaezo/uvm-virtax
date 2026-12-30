//! `gpud` without virtax: gives every TCP connection of an unchanged smolvm shim
//! an executor of its own. A connection to the next port puts all of them to
//! sleep, wakes them in new processes from the shared device memory, and
//! answers with the times. The guests must have nothing under way then.
//!
//!     stub <uvm-virtax-executor> <port> <quota in MiB>
//!
//! The executors load the CUDA libraries, so LD_LIBRARY_PATH is for them.

#[path = "../src/control.rs"]
#[allow(dead_code)]
mod control;
#[path = "../../gpud/src/uvm.rs"]
#[allow(dead_code)]
mod uvm;

use control::{Message, SessionInfo};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::Instant;

/// One for every live session.
static SESSIONS: Mutex<Vec<Sender<Sender<String>>>> = Mutex::new(Vec::new());

struct Executor {
    child: Child,
    socket: OwnedFd,
    gpu: [u8; 16],
    uvm: Option<OwnedFd>,
    arena: (u64, u64),
}

impl Drop for Executor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Wait for one of `(descriptor, events)`; false after `ms`.
fn poll(fds: &[(&dyn AsRawFd, i16)], ms: i32) -> bool {
    let entry = |(fd, events): &(&dyn AsRawFd, i16)| libc::pollfd {
        fd: fd.as_raw_fd(),
        events: *events,
        revents: 0,
    };
    let mut entries: Vec<_> = fds.iter().map(entry).collect();
    // SAFETY: valid entries, as many as given.
    unsafe { libc::poll(entries.as_mut_ptr(), entries.len() as _, ms) > 0 }
}

impl Executor {
    fn start(program: &str, quota: u64) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("stub-{}-{n}", std::process::id()));
        let listener = control::listen(&path).unwrap();
        let mut command = Command::new(program);
        let child = command.arg(&path).args(["gpu", &quota.to_string()]);
        let child = child.spawn().unwrap();
        assert!(poll(&[(&listener, libc::POLLIN)], 60_000), "no executor");
        let null = std::ptr::null_mut();
        // SAFETY: accept returns a new descriptor.
        let socket =
            unsafe { OwnedFd::from_raw_fd(libc::accept(listener.as_raw_fd(), null, null as _)) };
        std::fs::remove_file(&path).unwrap();
        assert!(poll(&[(&socket, libc::POLLIN)], 60_000));
        let Some((
            Message::Ready {
                gpu_uuid,
                arena_base,
                arena_len,
                ..
            },
            uvm,
        )) = control::receive(&socket).unwrap()
        else {
            panic!("not ready");
        };
        let gpu = u128::from_str_radix(&gpu_uuid, 16).unwrap().to_be_bytes();
        let arena = (arena_base, arena_len);
        Executor {
            child,
            socket,
            gpu,
            uvm,
            arena,
        }
    }

    fn ask(&self, message: Message, fd: Option<BorrowedFd>) -> (Message, Option<OwnedFd>) {
        control::send(&self.socket, &message, fd).unwrap();
        assert!(poll(&[(&self.socket, libc::POLLIN)], 120_000), "no answer");
        control::receive(&self.socket)
            .unwrap()
            .expect("the executor is gone")
    }

    /// A connection to the session, with nothing on its way.
    fn attach(&self, token: &str, executed: u64) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let theirs: OwnedFd = listener.accept().unwrap().0.into();
        let (sent, received, token) = (executed, executed, token.to_string());
        let attach = Message::Attach {
            token,
            sent,
            received,
        };
        let (answer, _) = self.ask(attach, Some(theirs.as_fd()));
        assert_eq!(answer, Message::Attached { executed });
        ours.read_exact(&mut [0; 40]).unwrap(); // Welcome: this shim does not know it
        ours.set_nodelay(true).unwrap();
        ours.set_nonblocking(true).unwrap();
        ours
    }

    /// Sleep and wake.
    fn swap(self, token: &str, program: &str, quota: u64) -> (Self, TcpStream, String) {
        let clock = Instant::now();
        let paused = self.ask(
            Message::Pause {
                deadline_ms: 10_000,
            },
            None,
        );
        let (Message::Paused { sessions, ranges }, Some(catalog)) = paused else {
            panic!("not paused: {:?}", paused.0);
        };
        let gpud = uvm::Uvm::open(self.gpu).unwrap();
        let (base, length) = self.arena;
        let layer = gpud.layer(length).unwrap();
        let mut shared = 0;
        let from = self.uvm.as_ref().expect("needs the patched nvidia-uvm");
        for &(at, length) in &ranges {
            shared += layer.take(at - base, from.as_fd(), at, length).unwrap();
        }
        let took = clock.elapsed();
        drop(self);
        let gone = clock.elapsed() - took;
        let executor = Executor::start(program, quota);
        let started = clock.elapsed() - took - gone;
        let to = executor.uvm.as_ref().unwrap();
        for &(at, length) in &ranges {
            layer.give(at - base, to.as_fd(), at, length).unwrap();
        }
        let executed = sessions[0].executed;
        let token = token.to_string();
        let info = SessionInfo {
            token: token.clone(),
            executed,
        };
        let restore = Message::Restore {
            sessions: vec![info],
        };
        let (answer, _) = executor.ask(restore, Some(catalog.as_fd()));
        assert_eq!(answer, Message::Restored);
        let restored = clock.elapsed() - took - gone - started;
        let stream = executor.attach(&token, executed);
        let report = format!(
            "request {executed}, {} MiB in {} ranges: take {took:.1?}, exit {gone:.1?}, start {started:.1?}, restore {restored:.1?}\n",
            shared >> 20,
            ranges.len(),
        );
        (executor, stream, report)
    }
}

/// Move what is there from one socket to the other. False at the end.
fn relay(from: &mut TcpStream, to: &mut TcpStream, buffer: &mut Vec<u8>) -> bool {
    let quiet = |e: &std::io::Error| e.kind() == ErrorKind::WouldBlock;
    if buffer.is_empty() {
        buffer.resize(1 << 20, 0);
        let got = from.read(buffer);
        buffer.truncate(*got.as_ref().unwrap_or(&0));
        match got {
            Ok(0) => return false,
            Err(e) => return quiet(&e),
            Ok(_) => {}
        }
    }
    match to.write(buffer) {
        Ok(n) => drop(buffer.drain(..n)),
        Err(e) => return quiet(&e),
    }
    true
}

fn session(mut guest: TcpStream, swaps: Receiver<Sender<String>>, program: &str, quota: u64) {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let token = format!("{:032x}", NEXT.fetch_add(1, Ordering::Relaxed));
    let mut executor = Executor::start(program, quota);
    let mut stream = executor.attach(&token, 0);
    guest.set_nodelay(true).unwrap();
    guest.set_nonblocking(true).unwrap();
    let (mut requests, mut replies) = (Vec::new(), Vec::new());
    loop {
        let want = |buffer: &Vec<u8>| match buffer.is_empty() {
            true => (libc::POLLIN, 0),
            false => (0, libc::POLLOUT),
        };
        let (from_guest, to_stream) = want(&requests);
        let (from_stream, to_guest) = want(&replies);
        let some = poll(
            &[
                (&guest, from_guest | to_guest),
                (&stream, from_stream | to_stream),
            ],
            20,
        );
        if some {
            if !relay(&mut guest, &mut stream, &mut requests)
                || !relay(&mut stream, &mut guest, &mut replies)
            {
                return;
            }
        } else if let Ok(done) = swaps.try_recv() {
            let report;
            (executor, stream, report) = executor.swap(&token, program, quota);
            done.send(report).unwrap();
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, program, port, quota] = &args[..] else {
        panic!("usage: stub <uvm-virtax-executor> <port> <quota in MiB>");
    };
    let program: &'static str = program.clone().leak();
    let port: u16 = port.parse().unwrap();
    let quota = quota.parse::<u64>().unwrap() << 20;
    let guests = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let orders = TcpListener::bind(("127.0.0.1", port + 1)).unwrap();
    std::thread::spawn(move || {
        for order in orders.incoming() {
            let (done, reports) = channel();
            // Sessions which have ended drop out here.
            let mut sessions = SESSIONS.lock().unwrap();
            sessions.retain(|session| session.send(done.clone()).is_ok());
            drop((done, sessions));
            let reports: String = reports.iter().collect();
            eprint!("{reports}");
            let _ = order.unwrap().write_all(reports.as_bytes());
        }
    });
    println!("READY");
    for guest in guests.incoming() {
        let (swap, swaps) = channel();
        SESSIONS.lock().unwrap().push(swap);
        std::thread::spawn(move || session(guest.unwrap(), swaps, program, quota));
    }
}
