//! What UVM-Virtax adds to smolvm's session: it outlives its connection, can be
//! saved between two requests, and rebuilt in another process.
//!
//! The guest keeps every handle it has across a restore, so in this mode the
//! handles on the wire are names (see `Session::objects`) and the catalog lists
//! the objects by name. Device memory is not in the catalog: the arena is
//! cloned or dumped apart, and only its allocation map is saved here.

use super::arena::Arena;
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

/// Replies up to this size are kept for a guest that lost the connection. A
/// longer memory read is executed again: nothing has changed since.
const MAX_KEPT_REPLY: usize = 64 << 10;

const MAGIC: &[u8; 8] = b"UVXCAT01";
/// CUDA_ERROR_NOT_READY, what `stream_query` answers while work is pending.
const NOT_READY: i32 = 600;
/// The library calls that make an object, as (library, function, where in the
/// arguments the guest puts its id for it). Contexts of cuBLAS and cuDNN; tensor,
/// filter, convolution and backend descriptors of cuDNN; operation, layout and
/// preference of cuBLASLt. `LT_CREATE`, a cuBLASLt context, takes no id.
const LIB_CREATES: [(u8, u16, usize); 9] = [
    (1, 0, 0),
    (2, 0, 0),
    (2, 3, 0),
    (2, 6, 0),
    (2, 9, 0),
    (3, 0, 4),
    (4, 0, 8),
    (4, 3, 28),
    (4, 6, 0),
];
const LT_CREATE: (u8, u16) = (4, 11);
/// And those that destroy it. Its id leads their arguments.
const LIB_DESTROYS: [(u8, u16); 10] = [
    (1, 1),
    (2, 1),
    (2, 5),
    (2, 8),
    (2, 11),
    (3, 1),
    (4, 1),
    (4, 4),
    (4, 7),
    (4, 12),
];
/// What sets a context's stream or mode: cublasSetStream_v2, SetWorkspace_v2,
/// SetMathMode, SetSmCountTarget and cudnnSetStream. The last call of each
/// counts. Every other call on a context leaves no trace in it.
const LIB_SETTERS: [(u8, u16); 5] = [(1, 7), (1, 8), (1, 9), (1, 35), (2, 2)];
const SET_STREAM: [(u8, u16); 2] = [(1, 7), (2, 2)];
/// cudnnBackendGetAttribute, which changes nothing in its descriptor.
const LIB_GETTER: (u8, u16) = (3, 3);
/// Most bytes of library calls to remember for a restore.
const MAX_LIB_LOG: usize = 64 << 20;

/// The reply to the last executed request.
#[derive(Default)]
pub(super) enum Last {
    /// It was quiet: there is none.
    #[default]
    None,
    Reply(Vec<u8>),
    /// A long memory read: the request, to execute again.
    Read(Vec<u8>),
    /// Too long to keep and not safe to repeat.
    Lost,
}

impl Last {
    pub(super) fn of(request: &[u8], reply: Option<&[u8]>) -> Self {
        match reply {
            None => Last::None,
            Some(reply) if reply.len() <= MAX_KEPT_REPLY => Last::Reply(reply.to_vec()),
            Some(_) if request.first() == Some(&(crate::proto::Op::MemcpyDtoH as u8)) => {
                Last::Read(request.to_vec())
            }
            Some(_) => Last::Lost,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Function {
    module: u64,
    name: String,
    attrs: Vec<(i32, i32)>,
}

/// A library call to make again: `order` is over all objects, because one can
/// refer to another.
#[derive(Clone, Serialize, Deserialize)]
struct LibCall {
    order: u64,
    object: u64,
    lib: u8,
    func: u16,
    args: Vec<u8>,
}

impl LibCall {
    fn is(&self, call: (u8, u16)) -> bool {
        (self.lib, self.func) == call
    }
}

/// Everything here is keyed by the guest's name for the object. Names grow, so
/// a `BTreeMap` lists modules in the order they were loaded.
#[derive(Default)]
pub(super) struct Objects {
    modules: BTreeMap<u64, Arc<[u8]>>,
    functions: BTreeMap<u64, Function>,
    function_names: HashMap<(u64, String), u64>,
    /// Creation flags.
    streams: HashMap<u64, u32>,
    events: HashMap<u64, u32>,
    /// (module, variable) → (address, bytes): the variables the guest asked for.
    globals: BTreeMap<(u64, String), (u64, u64)>,
    /// Library object → the calls that made it what it is, its create first.
    libs: HashMap<u64, Vec<LibCall>>,
    lib_calls: u64,
    lib_bytes: usize,
    /// Raw handles the guest holds, and objects past `MAX_LIB_LOG`: a snapshot
    /// cannot bring them back.
    raw: HashSet<u64>,
    captures: i32,
}

/// Bytes of the catalog file, `(offset, length)`.
type Blob = (u64, u64);

#[derive(Serialize, Deserialize)]
struct Context {
    name: u64,
    device: i32,
    primary: bool,
}

/// A stream or an event.
#[derive(Serialize, Deserialize)]
struct Object {
    name: u64,
    ctx: u64,
    flags: u32,
}

#[derive(Serialize, Deserialize)]
struct Module {
    name: u64,
    ctx: u64,
    image: Blob,
}

#[derive(Serialize, Deserialize)]
struct Global {
    module: u64,
    name: String,
    address: u64,
    bytes: Blob,
}

#[derive(Serialize, Deserialize)]
enum SavedLast {
    None,
    Reply(Blob),
    Read(Blob),
    Lost,
}

/// The catalog file is `MAGIC`, the place of this JSON, the blobs, the JSON.
#[derive(Serialize, Deserialize)]
struct Catalog {
    gpu_name: String,
    driver_version: i32,
    executed: u64,
    quiet_sticky: i32,
    last: SavedLast,
    next_id: u64,
    contexts: Vec<Context>,
    retains: HashMap<i32, u32>,
    current: u64,
    modules: Vec<Module>,
    functions: Vec<(u64, Function)>,
    streams: Vec<Object>,
    events: Vec<Object>,
    pools: Vec<u64>,
    libs: Vec<LibCall>,
    globals: Vec<Global>,
    arena: Arena,
    vmm_names: HashMap<u64, u64>,
}

/// A name no raw handle can equal: those are user-space pointers. Even, as
/// PyTorch keeps a flag in the low bit of a stream it did not create.
fn name(next_id: &mut u64) -> u64 {
    *next_id += 1;
    (1 << 62) | (*next_id << 4)
}

fn cuda(what: impl std::fmt::Display) -> impl FnOnce(i32) -> String {
    move |code| format!("{what}: CUDA error {code}")
}

// ---- called from `dispatch`; all of them do nothing in smolvm's own mode ----

impl Session {
    pub(super) fn name_module(&mut self, raw: u64, image: &Arc<[u8]>) -> u64 {
        let Some(objects) = &mut self.objects else {
            return raw;
        };
        // The same image is often loaded again: keep one copy.
        let known = objects.modules.values().find(|known| *known == image);
        let image = known.unwrap_or(image).clone();
        let name = name(&mut self.next_id);
        objects.modules.insert(name, image);
        self.modules.insert(name, raw);
        name
    }

    pub(super) fn name_function(&mut self, raw: u64, module: u64, function: &str) -> u64 {
        let Some(objects) = &mut self.objects else {
            return raw;
        };
        let key = (module, function.to_string());
        if let Some(&name) = objects.function_names.get(&key) {
            return name;
        }
        let name = name(&mut self.next_id);
        objects.function_names.insert(key, name);
        objects.functions.insert(
            name,
            Function {
                module,
                name: function.into(),
                attrs: Vec::new(),
            },
        );
        self.functions.insert(name, raw);
        name
    }

    pub(super) fn name_stream(&mut self, raw: u64, flags: u32) -> u64 {
        let Some(objects) = &mut self.objects else {
            return raw;
        };
        let name = name(&mut self.next_id);
        objects.streams.insert(name, flags);
        self.streams.insert(name, raw);
        name
    }

    pub(super) fn name_event(&mut self, raw: u64, flags: u32) -> u64 {
        let Some(objects) = &mut self.objects else {
            return raw;
        };
        let name = name(&mut self.next_id);
        objects.events.insert(name, flags);
        self.events.insert(name, raw);
        name
    }

    pub(super) fn forget_module(&mut self, module: u64) {
        let Some(objects) = &mut self.objects else {
            return;
        };
        objects.modules.remove(&module);
        objects.globals.retain(|(owner, _), _| *owner != module);
        objects
            .function_names
            .retain(|(owner, _), _| *owner != module);
        let functions = &mut self.functions;
        objects.functions.retain(|name, function| {
            let keep = function.module != module;
            if !keep {
                functions.remove(name);
            }
            keep
        });
    }

    pub(super) fn forget_stream(&mut self, stream: u64) {
        if let Some(objects) = &mut self.objects {
            objects.streams.remove(&stream);
        }
    }

    pub(super) fn forget_event(&mut self, event: u64) {
        if let Some(objects) = &mut self.objects {
            objects.events.remove(&event);
        }
    }

    pub(super) fn note_func_attr(&mut self, function: u64, attrib: i32, value: i32) {
        let objects = self.objects.as_mut();
        if let Some(function) = objects.and_then(|o| o.functions.get_mut(&function)) {
            function.attrs.retain(|&(known, _)| known != attrib);
            function.attrs.push((attrib, value));
        }
    }

    pub(super) fn note_global(&mut self, module: u64, name: &str, address: u64, bytes: u64) {
        if let Some(objects) = &mut self.objects {
            let key = (module, name.to_string());
            objects.globals.insert(key, (address, bytes));
        }
    }

    /// [`Self::note_global`] for a `LibCall`: the name and the 16-byte answer.
    pub(super) fn note_library_global(&mut self, module: u64, name: &[u8], out: &[u8]) {
        if let (Some(address), Some(bytes)) = (read_u64(out), read_u64(&out[8..])) {
            self.note_global(module, &String::from_utf8_lossy(name), address, bytes);
        }
    }

    pub(super) fn note_capture(&mut self, change: i32) {
        if let Some(objects) = &mut self.objects {
            // An end without a begin is the guest's mistake.
            objects.captures = (objects.captures + change).max(0);
        }
    }

    /// Follow the library objects through a call that succeeded.
    pub(super) fn note_lib_call(
        &mut self,
        b: &mut dyn Backend,
        lib: u8,
        func: u16,
        args: &[u8],
        out: &mut Vec<u8>,
    ) {
        let Some(objects) = &mut self.objects else {
            return;
        };
        let lead = read_u64(args).unwrap_or(0);
        let returned = read_u64(out).unwrap_or(0);
        let created = LIB_CREATES.iter().find(|&&(l, f, _)| (l, f) == (lib, func));
        if (lib, func) == LT_CREATE {
            // The guest gets the raw pointer here: give this a name too.
            let name = name(&mut self.next_id);
            b.lib_handle_alias(name, returned);
            *out = name.to_le_bytes().to_vec();
            objects.log_lib(name, lib, func, args);
        } else if let Some(&(.., at)) = created {
            // Only an id with the top bit set is one (`VHANDLE_TAG`).
            match args.get(at..).and_then(read_u64).filter(|id| id >> 63 == 1) {
                Some(id) => {
                    objects.forget_lib(id);
                    objects.log_lib(id, lib, func, args);
                }
                None => drop(objects.raw.insert(returned)),
            }
        } else if LIB_DESTROYS.contains(&(lib, func)) {
            objects.forget_lib(lead);
        } else if (lib, func) == (6, 5) {
            objects.raw.insert(returned); // cuLibraryLoadData
        } else if (lib, func) == (6, 6) {
            objects.raw.remove(&lead); // cuLibraryUnload
        } else if let Some(create) = objects.libs.get(&lead).map(|calls| &calls[0]) {
            let context = [(1, 0), (2, 0), LT_CREATE].iter().any(|&c| create.is(c));
            let kept = match context {
                true => LIB_SETTERS.contains(&(lib, func)),
                false => (lib, func) != LIB_GETTER,
            };
            if kept {
                objects.log_lib(lead, lib, func, args);
            }
        }
    }
}

impl Objects {
    fn log_lib(&mut self, object: u64, lib: u8, func: u16, args: &[u8]) {
        let calls = self.libs.entry(object).or_default();
        if LIB_SETTERS.contains(&(lib, func)) {
            calls.retain(|call| {
                let keep = !call.is((lib, func));
                self.lib_bytes -= if keep { 0 } else { call.args.len() + 64 };
                keep
            });
        }
        // 64 for the entry itself.
        if self.lib_bytes + args.len() + 64 > MAX_LIB_LOG {
            self.raw.insert(object);
            if calls.is_empty() {
                self.libs.remove(&object);
            }
            return;
        }
        self.lib_bytes += args.len() + 64;
        self.lib_calls += 1;
        calls.push(LibCall {
            order: self.lib_calls,
            object,
            lib,
            func,
            args: args.to_vec(),
        });
    }

    fn forget_lib(&mut self, object: u64) {
        self.raw.remove(&object);
        for call in self.libs.remove(&object).into_iter().flatten() {
            self.lib_bytes -= call.args.len() + 64;
        }
    }
}

// ---- called by the executor -------------------------------------------------

impl Session {
    /// A session for the calling thread, which must serve all of it. It ends
    /// with the process: `reclaim_session` is only for smolvm's own mode, where
    /// a session dies with its connection.
    pub fn new(quota: u64) -> Self {
        begin_connection();
        Session {
            vram_limit_bytes: Some(quota),
            objects: Some(Objects::default()),
            ..Session::default()
        }
    }

    pub fn executed(&self) -> u64 {
        self.executed
    }

    /// The last request's reply once more, for a guest that never received it.
    pub fn last_reply(&mut self, b: &mut dyn Backend) -> std::io::Result<Option<Vec<u8>>> {
        Ok(match &self.last {
            Last::None => None,
            Last::Reply(reply) => Some(reply.clone()),
            Last::Read(request) => {
                let request = decode_request(request)?;
                let (status, resp) = dispatch(self, b, request);
                Some(encode_response(status, &resp))
            }
            Last::Lost => Some(encode_response(CUDA_ERROR_NOT_SUPPORTED, &Response::Ok)),
        })
    }

    /// Wait until the device has done everything this session asked for.
    pub fn quiesce(&self, b: &mut dyn Backend, deadline: Instant) -> Result<(), String> {
        let before = b.ctx_get_current();
        let result = self.quiesce_contexts(b, deadline);
        b.ctx_set_current(before)
            .map_err(cuda("restoring the context"))?;
        result
    }

    fn quiesce_contexts(&self, b: &mut dyn Backend, deadline: Instant) -> Result<(), String> {
        for ctx in self.live_contexts().map(|(_, raw)| raw) {
            b.ctx_set_current(ctx).map_err(cuda("cuCtxSetCurrent"))?;
            let own = self.streams.values().copied();
            let own = own.filter(|&raw| owner(&WORKER_STREAMS, raw) == Some(ctx));
            // The default and the per-thread stream have no handle of their own.
            for stream in own.chain([0, 2]) {
                while b.stream_query(stream).map_err(cuda("cuStreamQuery"))? == NOT_READY {
                    if Instant::now() >= deadline {
                        return Err("the device is still busy at the deadline".into());
                    }
                    std::thread::sleep(Duration::from_micros(50));
                }
            }
            b.ctx_synchronize().map_err(cuda("cuCtxSynchronize"))?;
        }
        Ok(())
    }

    /// Named contexts that exist, each once per name.
    fn live_contexts(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        let named = self.contexts.iter().map(|(&name, &raw)| (name, raw));
        named.filter(|(_, raw)| self.context_devices.contains_key(raw))
    }

    fn context_name(&self, raw: u64) -> Option<u64> {
        if raw == 0 {
            return Some(0);
        }
        self.live_contexts().find(|&(_, r)| r == raw).map(|c| c.0)
    }

    fn enter(&self, b: &mut dyn Backend, ctx: u64) -> Result<(), String> {
        let raw = match ctx {
            0 => 0,
            name => *self.contexts.get(&name).ok_or("an unknown context")?,
        };
        if raw != b.ctx_get_current() {
            b.ctx_set_current(raw).map_err(cuda("cuCtxSetCurrent"))?;
        }
        Ok(())
    }

    /// What this session holds that a catalog cannot describe. Saving it anyway
    /// would let the machine sleep and wake without that state.
    fn unsaveable(&self, objects: &Objects) -> Option<&'static str> {
        let kinds = [
            (
                objects.captures != 0 || !self.owned_graph_reals.is_empty(),
                "CUDA graphs (run with --enforce-eager)",
            ),
            (!objects.raw.is_empty(), "raw library handles"),
            (!self.owned_mem_pools.is_empty(), "memory pools"),
            (!self.cublas_handles.is_empty(), "direct cuBLAS handles"),
            (!self.peer_contexts.is_empty(), "peer access"),
            (
                !self.ipc_exported_mem.is_empty()
                    || !self.ipc_exported_events.is_empty()
                    || !self.ipc_opened_mem.is_empty()
                    || !self.ipc_opened_events.is_empty(),
                "CUDA IPC",
            ),
            (self.device_pinned, "a pinned device"),
        ];
        kinds.iter().find(|(held, _)| *held).map(|&(_, what)| what)
    }

    /// Write the catalog to the empty `file`. The device must be quiet.
    ///
    /// ponytail: module images are written again on every pause. Keep them in
    /// one append-only file if that shows in the capture time.
    pub fn save(&self, b: &mut dyn Backend, file: &File) -> Result<(), String> {
        let before = b.ctx_get_current();
        let result = self.save_objects(b, file);
        b.ctx_set_current(before)
            .map_err(cuda("restoring the context"))?;
        result
    }

    fn save_objects(&self, b: &mut dyn Backend, file: &File) -> Result<(), String> {
        let objects = self.objects.as_ref().ok_or("not a snapshot session")?;
        if let Some(what) = self.unsaveable(objects) {
            return Err(format!("the session holds {what}: not supported"));
        }
        let mut end = 24;
        let mut blob = |bytes: &[u8]| -> Result<Blob, String> {
            let at = end;
            file.write_all_at(bytes, at)
                .map_err(|e| format!("writing the catalog: {e}"))?;
            end += bytes.len() as u64;
            Ok((at, bytes.len() as u64))
        };
        // An object whose context is gone went with it.
        let place = |reg, table: &HashMap<u64, u64>, name: &u64| {
            let raw = table.get(name)?;
            Some((*raw, self.context_name(owner(reg, *raw)?)?))
        };
        let mut images: HashMap<*const u8, Blob> = HashMap::new();
        let mut modules = Vec::new();
        for (name, image) in &objects.modules {
            let Some((_, ctx)) = place(&WORKER_MODULES, &self.modules, name) else {
                continue;
            };
            let image = match images.entry(image.as_ptr()) {
                Entry::Occupied(known) => *known.get(),
                Entry::Vacant(new) => *new.insert(blob(image)?),
            };
            modules.push(Module {
                name: *name,
                ctx,
                image,
            });
        }
        let module_of = |name| modules.iter().find(|m| m.name == name);
        let mut globals = Vec::new();
        for ((module, name), &(address, bytes)) in &objects.globals {
            let Some(owner) = module_of(*module) else {
                continue;
            };
            self.enter(b, owner.ctx)?;
            let bytes = b.memcpy_dtoh(address, bytes, 0);
            globals.push(Global {
                module: *module,
                name: name.clone(),
                address,
                bytes: blob(&bytes.map_err(cuda(format!("reading global {name}")))?)?,
            });
        }
        let functions = objects.functions.iter();
        let functions = functions.filter(|(_, f)| module_of(f.module).is_some());
        let listed = |reg, table: &HashMap<u64, u64>, flags: &HashMap<u64, u32>| {
            let mut list: Vec<Object> = flags
                .iter()
                .filter_map(|(name, &flags)| {
                    let (_, ctx) = place(reg, table, name)?;
                    Some(Object {
                        name: *name,
                        ctx,
                        flags,
                    })
                })
                .collect();
            list.sort_unstable_by_key(|o| o.name);
            list
        };
        let streams = listed(&WORKER_STREAMS, &self.streams, &objects.streams);
        let mut libs: Vec<LibCall> = objects.libs.values().flatten().cloned().collect();
        // A stream destroyed since is the guest's loss, not the snapshot's.
        libs.retain(|call| {
            let stream = call.args.get(8..).and_then(read_u64).unwrap_or(0);
            !SET_STREAM.contains(&(call.lib, call.func))
                || stream <= 2
                || streams.iter().any(|s| s.name == stream)
        });
        libs.sort_unstable_by_key(|call| call.order);
        let mut contexts: Vec<Context> = self
            .live_contexts()
            .map(|(name, raw)| Context {
                name,
                device: self.context_devices[&raw],
                primary: !self.owned_contexts.contains(&raw),
            })
            .collect();
        contexts.sort_unstable_by_key(|c| c.name);
        let catalog = Catalog {
            gpu_name: b.device_get_name(0).map_err(cuda("cuDeviceGetName"))?,
            driver_version: b.driver_get_version().map_err(cuda("cuDriverGetVersion"))?,
            executed: self.executed,
            quiet_sticky: self.quiet_sticky,
            last: match &self.last {
                Last::None => SavedLast::None,
                Last::Reply(bytes) => SavedLast::Reply(blob(bytes)?),
                Last::Read(bytes) => SavedLast::Read(blob(bytes)?),
                Last::Lost => SavedLast::Lost,
            },
            next_id: self.next_id,
            contexts,
            retains: self.primary_retains.clone(),
            current: self.context_name(self.current_context).unwrap_or(0),
            functions: functions
                .map(|(&name, f)| {
                    let copy = Function {
                        module: f.module,
                        name: f.name.clone(),
                        attrs: f.attrs.clone(),
                    };
                    (name, copy)
                })
                .collect(),
            events: listed(&WORKER_EVENTS, &self.events, &objects.events),
            streams,
            pools: self.mem_pools.keys().copied().collect(),
            libs,
            globals,
            arena: b.arena().ok_or("this backend has no arena")?.clone(),
            vmm_names: self.vmm_vhandles.clone(),
            modules,
        };
        let json = serde_json::to_vec(&catalog).map_err(|e| e.to_string())?;
        let (at, len) = blob(&json)?;
        let header = [*MAGIC, at.to_le_bytes(), len.to_le_bytes()].concat();
        file.write_all_at(&header, 0)
            .map_err(|e| format!("writing the catalog: {e}"))
    }

    /// Rebuild the session a catalog describes, in a process that has none yet.
    /// Arena memory is already in place. After an error the process holds half
    /// of a session and must exit.
    pub fn restore(b: &mut dyn Backend, file: &File, quota: u64) -> Result<Self, String> {
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        // Checked before anything is allocated for it.
        let blob = |(at, len): Blob| -> Result<Vec<u8>, String> {
            if at.checked_add(len).is_none_or(|end| end > size) {
                return Err("the catalog is truncated".into());
            }
            let mut bytes = vec![0; len as usize];
            file.read_exact_at(&mut bytes, at)
                .map_err(|e| format!("reading the catalog: {e}"))?;
            Ok(bytes)
        };
        let header = blob((0, 24))?;
        if !header.starts_with(MAGIC) {
            return Err("not a catalog".into());
        }
        let place = |at| read_u64(&header[at..]).unwrap_or(u64::MAX);
        let c: Catalog = serde_json::from_slice(&blob((place(8), place(16)))?)
            .map_err(|e| format!("bad catalog: {e}"))?;

        b.init().map_err(cuda("cuInit"))?;
        let gpu = b.device_get_name(0).map_err(cuda("cuDeviceGetName"))?;
        let driver = b.driver_get_version().map_err(cuda("cuDriverGetVersion"))?;
        if (&gpu, driver) != (&c.gpu_name, c.driver_version) {
            return Err(format!(
                "taken on {} with driver {}, this is {gpu} with {driver}",
                c.gpu_name, c.driver_version
            ));
        }
        let arena = b.arena().ok_or("this backend has no arena")?;
        arena.adopt(c.arena)?;
        let [allocated, reserved, mapped, physical] = arena.ledgers();

        let mut s = Session::new(quota);
        s.executed = c.executed;
        s.quiet_sticky = c.quiet_sticky;
        s.next_id = c.next_id;
        s.last = match c.last {
            SavedLast::None => Last::None,
            SavedLast::Reply(bytes) => Last::Reply(blob(bytes)?),
            SavedLast::Read(bytes) => Last::Read(blob(bytes)?),
            SavedLast::Lost => Last::Lost,
        };
        for (addr, bytes) in allocated {
            own_allocation(&mut s, addr, bytes);
            s.alloc_table.lock().unwrap().insert(addr, (bytes, false));
        }
        for (va, bytes) in reserved {
            device_range_register(RangeKind::Reservation, va);
            s.owned_vmm_reservations.insert(va, bytes);
        }
        for (va, bytes) in mapped {
            device_range_register(RangeKind::Mapping, va);
            s.owned_vmm_maps.insert(va, bytes);
            s.vmm_ranges.lock().unwrap().insert(va, bytes);
        }
        for (handle, bytes) in physical {
            worker_handle_register(&WORKER_VMM_HANDLES, handle, 0);
            s.owned_vmm_handles.insert(handle, bytes);
        }
        s.vmm_vhandles = c.vmm_names;

        for (&device, &count) in &c.retains {
            for _ in 0..count {
                retain_primary_context(&mut s, b, device)
                    .map_err(cuda("cuDevicePrimaryCtxRetain"))?;
            }
        }
        for ctx in c.contexts {
            let raw = if ctx.primary {
                let retained = s.primary_contexts.get(&ctx.device);
                *retained.ok_or("a primary context nobody retained")?
            } else {
                let raw = b.ctx_create(ctx.device).map_err(cuda("cuCtxCreate"))?;
                s.owned_contexts.insert(raw);
                s.context_devices.insert(raw, ctx.device);
                raw
            };
            s.contexts.insert(ctx.name, raw);
        }

        let mut objects = Objects::default();
        let mut images: HashMap<Blob, Arc<[u8]>> = HashMap::new();
        // Eagerly and in the original order: that is what makes the driver put
        // the modules' variables where they were.
        for m in c.modules {
            s.enter(b, m.ctx)?;
            let image = match images.entry(m.image) {
                Entry::Occupied(known) => known.get().clone(),
                Entry::Vacant(new) => new.insert(blob(m.image)?.into()).clone(),
            };
            let raw = b.module_load_data(&image);
            let raw = raw.map_err(cuda("loading a module"))?;
            worker_module_register(raw, b.ctx_get_current());
            s.owned_modules.insert(raw);
            s.modules.insert(m.name, raw);
            objects.modules.insert(m.name, image);
        }
        for g in c.globals {
            let raw = *s.modules.get(&g.module).ok_or("a global of no module")?;
            let owner = s.context_name(module_context(raw)).unwrap_or(0);
            s.enter(b, owner)?;
            let now = b.module_get_global(raw, &g.name);
            let now = now.map_err(cuda(format!("finding global {}", g.name)))?;
            if now != (g.address, g.bytes.1) {
                return Err(format!(
                    "global {} was {} bytes at {:#x}, now it is {} at {:#x}",
                    g.name, g.bytes.1, g.address, now.1, now.0
                ));
            }
            b.memcpy_htod(g.address, &blob(g.bytes)?, 0)
                .map_err(cuda(format!("writing global {}", g.name)))?;
            objects.globals.insert((g.module, g.name), now);
        }
        for (name, f) in c.functions {
            let raw = *s.modules.get(&f.module).ok_or("a function of no module")?;
            let owner = s.context_name(module_context(raw)).unwrap_or(0);
            s.enter(b, owner)?;
            let raw = b.module_get_function(raw, &f.name);
            let raw = raw.map_err(cuda(format!("finding function {}", f.name)))?;
            for &(attrib, value) in &f.attrs {
                b.func_set_attribute(raw, attrib, value)
                    .map_err(cuda(format!("attribute {attrib} of {}", f.name)))?;
            }
            s.functions.insert(name, raw);
            let key = (f.module, f.name.clone());
            objects.function_names.insert(key, name);
            objects.functions.insert(name, f);
        }
        for o in c.streams {
            s.enter(b, o.ctx)?;
            let raw = b.stream_create(o.flags).map_err(cuda("cuStreamCreate"))?;
            worker_handle_register(&WORKER_STREAMS, raw, b.ctx_get_current());
            s.owned_streams.insert(raw);
            s.streams.insert(o.name, raw);
            objects.streams.insert(o.name, o.flags);
        }
        for o in c.events {
            s.enter(b, o.ctx)?;
            let raw = b.event_create(o.flags).map_err(cuda("cuEventCreate"))?;
            worker_handle_register(&WORKER_EVENTS, raw, b.ctx_get_current());
            // Recorded, so that cuEventElapsedTime on it still has an answer.
            b.event_record(raw, 0).map_err(cuda("cuEventRecord"))?;
            s.owned_events.insert(raw);
            s.events.insert(o.name, raw);
            objects.events.insert(o.name, o.flags);
        }
        if !c.pools.is_empty() {
            // Only the default pool's names get here (see `unsaveable`).
            let pool = b.device_get_default_mem_pool(0);
            let pool = pool.map_err(cuda("cuDeviceGetDefaultMemPool"))?;
            worker_handle_register(&WORKER_MEM_POOLS, pool, 0);
            s.mem_pools.extend(c.pools.iter().map(|&name| (name, pool)));
        }
        s.enter(b, c.current)?;
        s.current_context = b.ctx_get_current();
        // Verified only against the CPU emulation: no library runs there.
        // ponytail: a cuDNN backend descriptor that refers to one the guest has
        // destroyed already fails here. Keep the log of what others hold then.
        for call in c.libs {
            let LibCall {
                object, lib, func, ..
            } = call;
            let what = format!("library {lib} object {object:#x}, call {func}");
            let out = match b.lib_call(lib, func, &call.args, &s.streams) {
                Ok((0, out)) => out,
                Ok((code, _)) | Err(code) => return Err(format!("{what}: error {code}")),
            };
            if call.is(LT_CREATE) {
                let raw = read_u64(&out).ok_or(format!("{what}: no handle"))?;
                b.lib_handle_alias(object, raw);
            }
            objects.log_lib(object, lib, func, &call.args);
        }
        s.objects = Some(objects);
        Ok(s)
    }
}

/// The context a live handle of this process was created in.
fn owner(reg: &'static WorkerHandles, raw: u64) -> Option<u64> {
    reg.live.lock().unwrap().get(&raw).map(|h| h.owner)
}
