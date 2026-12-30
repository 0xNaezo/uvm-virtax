//! The socket between an executor and `gpud`: SOCK_SEQPACKET, one JSON message
//! per packet, descriptors beside it. `gpud` needs the same few lines.

use serde::{Deserialize, Serialize};
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Longest message. A default socket buffer (208 KiB) holds it.
const MAX_MESSAGE: usize = 64 << 10;
/// Descriptors a packet may carry; no message has more than one.
const MAX_FDS: usize = 4;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// 32 hex digits.
    pub token: String,
    pub executed: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Message {
    // executor → gpud
    /// Beside it the uvm descriptor, if the backend has one.
    Ready {
        gpu_uuid: String,
        driver: String,
        arena_base: u64,
        arena_len: u64,
        sessions: Vec<SessionInfo>,
    },
    Attached {
        executed: u64,
    },
    /// Beside it the catalog. Ranges are `(address, bytes)`.
    Paused {
        sessions: Vec<SessionInfo>,
        ranges: Vec<(u64, u64)>,
    },
    Restored,
    Dumped,
    Loaded,
    Failed {
        why: String,
    },
    // gpud → executor
    /// Beside it the guest's TCP connection.
    Attach {
        token: String,
        sent: u64,
        received: u64,
    },
    Pause {
        deadline_ms: u64,
    },
    Resume,
    /// Beside it the catalog.
    Restore {
        sessions: Vec<SessionInfo>,
    },
    /// Beside each the file for the arena's bytes.
    Dump,
    Load,
}

fn invalid(what: impl ToString) -> Error {
    Error::new(ErrorKind::InvalidData, what.to_string())
}

fn seqpacket() -> Result<OwnedFd> {
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: a new descriptor, owned from here on.
    unsafe {
        match libc::socket(libc::AF_UNIX, kind, 0) {
            -1 => Err(Error::last_os_error()),
            fd => Ok(OwnedFd::from_raw_fd(fd)),
        }
    }
}

fn address(path: &Path) -> Result<libc::sockaddr_un> {
    // SAFETY: all-zero is a valid sockaddr_un.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as _;
    let path = path.as_os_str().as_bytes();
    if path.len() >= address.sun_path.len() {
        return Err(invalid("the socket path is too long"));
    }
    for (to, from) in address.sun_path.iter_mut().zip(path) {
        *to = *from as _;
    }
    Ok(address)
}

const ADDRESS_LEN: libc::socklen_t = std::mem::size_of::<libc::sockaddr_un>() as _;

/// Connect without waiting: a full backlog is an error like any other.
pub fn connect(path: &Path) -> Result<OwnedFd> {
    let (socket, address) = (seqpacket()?, address(path)?);
    // SAFETY: `address` is a sockaddr_un of the length given.
    match unsafe { libc::connect(socket.as_raw_fd(), (&raw const address).cast(), ADDRESS_LEN) } {
        0 => Ok(socket),
        _ => Err(Error::last_os_error()),
    }
}

/// The other end, for `gpud` and the tests.
#[allow(dead_code)]
pub fn listen(path: &Path) -> Result<OwnedFd> {
    let (socket, address) = (seqpacket()?, address(path)?);
    // SAFETY: as in `connect`.
    let bound = unsafe {
        libc::bind(socket.as_raw_fd(), (&raw const address).cast(), ADDRESS_LEN) == 0
            && libc::listen(socket.as_raw_fd(), 64) == 0
    };
    bound.then_some(socket).ok_or_else(Error::last_os_error)
}

/// Send one message. A peer that does not read is an error, not a wait.
pub fn send(socket: &OwnedFd, message: &Message, fd: Option<BorrowedFd>) -> Result<()> {
    let mut json = serde_json::to_vec(message)?;
    if json.len() > MAX_MESSAGE {
        return Err(invalid("the message is too long"));
    }
    let mut part = libc::iovec {
        iov_base: json.as_mut_ptr().cast(),
        iov_len: json.len(),
    };
    let mut control = [0u64; 8]; // aligned for a cmsghdr, room for one descriptor
    let fd_len = std::mem::size_of::<i32>() as u32;
    // SAFETY: `header` points at the live buffers above, and the one control
    // message written fits `control`.
    let sent = unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_iov = &mut part;
        header.msg_iovlen = 1;
        if let Some(fd) = fd {
            header.msg_control = control.as_mut_ptr().cast();
            header.msg_controllen = libc::CMSG_SPACE(fd_len) as _;
            let entry = libc::CMSG_FIRSTHDR(&header);
            (*entry).cmsg_level = libc::SOL_SOCKET;
            (*entry).cmsg_type = libc::SCM_RIGHTS;
            (*entry).cmsg_len = libc::CMSG_LEN(fd_len) as _;
            let data = libc::CMSG_DATA(entry).cast::<i32>();
            data.write_unaligned(fd.as_raw_fd());
        }
        libc::sendmsg(socket.as_raw_fd(), &header, libc::MSG_NOSIGNAL)
    };
    match sent {
        -1 => Err(Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Receive one message with the descriptor it must carry, if it must carry one.
/// `None` is the end of the connection.
pub fn receive(socket: &OwnedFd) -> Result<Option<(Message, Option<OwnedFd>)>> {
    let mut bytes = vec![0u8; MAX_MESSAGE];
    let mut part = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut control = [0u64; 8]; // CMSG_SPACE(MAX_FDS * 4) is 32 bytes
    let mut fds = Vec::new();
    // SAFETY: `header` points at live buffers of the lengths given; the kernel
    // fills in whole control messages, and every descriptor in them is new and
    // owned by this process.
    let (received, flags) = unsafe {
        let mut header: libc::msghdr = std::mem::zeroed();
        header.msg_iov = &mut part;
        header.msg_iovlen = 1;
        header.msg_control = control.as_mut_ptr().cast();
        header.msg_controllen = libc::CMSG_SPACE((MAX_FDS * 4) as u32) as _;
        let received = libc::recvmsg(socket.as_raw_fd(), &mut header, libc::MSG_CMSG_CLOEXEC);
        if received < 0 {
            return Err(Error::last_os_error());
        }
        let mut entry = libc::CMSG_FIRSTHDR(&header);
        while !entry.is_null() {
            if (*entry).cmsg_level == libc::SOL_SOCKET && (*entry).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*entry).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(entry).cast::<i32>();
                for i in 0..bytes / 4 {
                    fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                }
            }
            entry = libc::CMSG_NXTHDR(&header, entry);
        }
        (received as usize, header.msg_flags)
    };
    if received == 0 {
        return Ok(None);
    }
    if flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        return Err(invalid("the message was cut short"));
    }
    let message: Message = serde_json::from_slice(&bytes[..received]).map_err(invalid)?;
    let wanted = match message {
        Message::Attach { .. } | Message::Restore { .. } | Message::Paused { .. } => 1,
        Message::Dump | Message::Load => 1,
        Message::Ready { .. } => fds.len().min(1), // the CPU backend has none
        _ => 0,
    };
    if fds.len() != wanted {
        return Err(invalid(format!("{} descriptors, not {wanted}", fds.len())));
    }
    Ok(Some((message, fds.pop())))
}
