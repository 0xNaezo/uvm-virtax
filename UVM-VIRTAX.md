# UVM-Virtax: техническая спецификация проекта

**Цель:** аппаратный Copy-on-Write VRAM в открытом драйвере ядра `nvidia-uvm.ko`, суб-секундный GPU-форк, hibernate в `0 MiB` и живой `vx machine move` для немодифицированных **PyTorch / vLLM / llama.cpp** на **100% стоковом `virtax` 0.1.27**.

Связанные документы: [HACKATHON.md](HACKATHON.md), [COMPETITORS.md](COMPETITORS.md).

---

## 1. Общая архитектура системы

Ключевая идея: **ядро `virtax` не патчится вообще** (работаем на закреплённом стоке `0.1.27` через официальные `host_services`, `guest_services`, `Hosted/WhoIs`, `Cluster/Events` и общий пул), а патчится **открытый ядерный драйвер NVIDIA (`nvidia-uvm.ko` из `NVIDIA/open-gpu-kernel-modules`)** — превращая его в буквальный GPU-двойник `virtax_host.ko`.

```text
+======================================================================================+
|                           GUEST VM (stock virtax 0.1.27)                             |
|  [Unmodified PyTorch / vLLM / FlashAttention / llama.cpp / nvidia-smi]               |
|            |                                       |                                 |
|   libcuda.so.1 + libnvidia-ml.so.1 (Shim)    [uvm-virtax-guest] (guest_service)      |
|   - Driver API + cuGetExportTable tramp.     - Hooks: before-capture,                |
|   - Reconnect-transparent framed RPC           after-start-from-point, after-wake    |
|   - Monotonic seq_no + quiesce barrier       - Хранит gpu_checkpoint_id в RAM/диске  |
+====================|=================================================================+
                     | TCP (pipelined, TCP_NODELAY) -> 10.64.255.200:9400
                     | (работает даже при полностью закрытом egress!)
+====================v=================================================================+
|                           WORKER A (bare-metal KVM + NVIDIA GPU)                     |
|  [uvm-virtax-host] ([[cluster.host_services]], юзер virtax-uvm-virtax-host)          |
|    - Авторизует peer_ip -> machine_id через virtax.cluster.Hosted/WhoIs              |
|    - Проксирует фреймы на 127.0.0.1:9401 с shared-secret из cluster.toml             |
|                     |                                                                |
|  [uvm-virtax-gpud] (systemd-демон, Rust) <---> Cluster/Events + S3/Pool chunk store  |
|    - Реестр сессий, граф слоёв, pre-copy миграция на Worker B (:9402)                |
|    - Пул прогретых процессов [uvm-gpu-exec] (1 процесс на VM = изоляция + свой VA)   |
|                     | memfd ring-buffer + futex (<3 мкс)                             |
|  [uvm-gpu-exec #1] [uvm-gpu-exec #2] ... [uvm-gpu-exec #8]  (C++/Rust + real CUDA)   |
|    - Единая детерминированная UVM-арена по ОДИНАКОВЫМ CUdeviceptr на всех форках     |
|    - Детерминированный replay-лог модулей, потоков, событий, CUDA Graphs             |
+=====================|================================================================+
                      | ioctl(/dev/nvidia-uvm): UVM_VIRTAX_*
+=====================v================================================================+
|              PATCHED nvidia-uvm.ko (open-gpu-kernel-modules, R570+)                  |
|  - uvm_cow_layer_t (неизменяемые цепочки слоёв 64 KiB чанков, kref, pinned)          |
|  - Аппаратные GPU MMU Replayable Page Faults (UVM_PROT_READ_ONLY -> Copy Engine DMA) |
|  - Dirty-bitmap (64 KiB) для инкрементального capture, hibernate и pre-copy move     |
+======================================================================================+
                                      ||
                 Direct Worker-to-Worker (:9402, 8x TCP / RDMA)
            + Content-Addressed BLAKE3 + Zstd 64 KiB Chunk Store (S3 / NFS)
                                      ||
+=====================================v================================================+
|                           WORKER B (bare-metal KVM + NVIDIA GPU)                     |
|   Идентичный стек: [uvm-virtax-host] + [uvm-virtax-gpud] + [patched nvidia-uvm.ko]   |
+======================================================================================+
```

### Почему это решает обе фатальные проблемы конкурентов (`wezn/virtax-gpu` и `iulio/vxgpu`)

1. **Почему `cuMemSetAccess(PROT_READ)` не работает:** на железе NVIDIA запись CUDA-ядра в VMM-страницу с `CU_MEM_ACCESS_FLAGS_PROT_READ` **не даёт восстановимый page fault**, а роняет **невосстановимый `CUDA_ERROR_ILLEGAL_ADDRESS`** и навсегда отравляет весь `CUcontext`.
2. **Почему статический PTX-анализ (`iulio/vxgpu`) не работает:** PyTorch, vLLM, FlashAttention, cuBLAS и cuDNN исполняют **закрытые SASS cubin-ядра** с косвенными указателями (таблицы блоков PagedAttention KV-cache) — статически вычислить записываемые буферы невозможно.
3. **Почему патч `nvidia-uvm.ko` работает на всём:** в Turing/Ampere/Ada/Hopper/Blackwell GPU MMU поддерживает **аппаратные Replayable Page Faults** для UVM-диапазонов (`uvm_va_block_t`) и **аппаратный Copy Engine DMA** (`gpu->parent->ce_hal->memcopy`). Любая инструкция `STG` внутри любого закрытого SASS-ядра при записи в страницу `UVM_PROT_READ_ONLY` приостанавливает warp, копирует 64 KiB **внутри VRAM без PCIe** за ~0.5–1.5 мкс, переключает PTE в `RW` и возобновляет warp (`UVM_GPU_REPLAY_TYPE_START`).
4. **Почему это полноценная интеграция с `virtax` (в отличие от `wezn/virtax-gpu`):** работают настоящие `Point`, кластер, `hibernate`/`wake`, `vx machine move`, `Hosted/WhoIs`, `Cluster/Events` и общий пул — без подмены `virtax-worker` локальным самописным воркером.

---

## 2. Структура репозитория

```text
uvm-virtax/
├── kernel-patch/                     # Патч + DKMS для NVIDIA/open-gpu-kernel-modules
│   ├── patches/
│   │   ├── 0001-uvm-cow-types-and-ioctl.patch
│   │   ├── 0002-uvm-cow-replayable-fault-break.patch
│   │   └── 0003-uvm-cow-freeze-clone-dma-ioctls.patch
│   ├── src/
│   │   ├── uvm_virtax_cow.h          # Структуры uvm_cow_layer_t, реестр, ioctl ABI
│   │   └── uvm_virtax_cow.c          # Реализация FREEZE/CLONE/PREBREAK/READ/POPULATE/STATS
│   ├── dkms.conf
│   └── tests/                        # Автономные C/CUDA тесты (Gate 1: CoW fault + CE DMA)
├── proto/
│   ├── wire.proto                    # Бинарный протокол RPC (guest <-> host <-> gpud)
│   └── migration.proto               # Протокол Worker A <-> Worker B (pre-copy + handoff)
├── guest/
│   ├── libcuda-shim/                 # C/Rust cdylib -> libcuda.so.1 (Driver API + ExportTable)
│   │   ├── src/driver_api.rs         # ~110 cu* функций + cuGetProcAddress_v2
│   │   ├── src/export_table.rs       # Трамплины cuGetExportTable для libcudart/PyTorch 2.x
│   │   ├── src/transport.rs          # Pipelined RPC, seq_no, прозрачный reconnect при move
│   │   ├── src/pinned_mem.rs         # cuMemAllocHost / HostRegister shadow buffers
│   │   └── src/quiesce.rs            # Барьер заморозки для before-capture / after-wake
│   ├── libnvml-shim/                 # Заглушка libnvidia-ml.so.1 (чтобы работал nvidia-smi в VM)
│   └── guest-service/                # Rust бинарник для [[cluster.guest_services]]
│       └── src/main.rs               # Хуки before-capture, after-start-from-point, after-wake
├── host/
│   ├── host-service/                 # Rust бинарник для [[cluster.host_services]] (10.64.255.200)
│   │   └── src/main.rs               # Hosted/WhoIs auth + форвардинг в uvm-virtax-gpud
│   ├── gpud/                         # Главный демон воркера (systemd, Rust)
│   │   ├── src/session.rs            # Жизненный цикл VM-сессий и пул прогретых uvm-gpu-exec
│   │   ├── src/events.rs             # Подписка на virtax Cluster/Events (hibernate/move/stop)
│   │   ├── src/layers.rs             # Граф слоёв, refcount, S3/pool BLAKE3+Zstd chunk store
│   │   ├── src/migration.rs          # Pre-copy раунды GPU + GRPC_FINAL_HANDOFF
│   │   └── src/metrics.rs            # HTTP/JSON + Prometheus метрики для живого дашборда
│   └── gpu-exec/                     # Подпроцесс-исполнитель (1 на VM, C++/Rust + real libcuda)
│       ├── src/va_arena.cpp          # Детерминированный аллокатор фиксированных CUdeviceptr
│       ├── src/uvm_ioctl.cpp         # Прямые ioctl к /dev/nvidia-uvm (UVM_VIRTAX_*)
│       ├── src/replay_log.cpp        # Лог контекстов, fatbin/cubin, streams, events, CUDA Graphs
│       └── src/dispatch.cpp          # Ring-buffer диспетчер RPC + PREBREAK_COW перед CE
├── cli/                              # Опциональный uvm-vx (status, stats, pre-warmed move, verify)
├── deploy/                           # cluster.toml шаблоны, OCI Dockerfile для guest, systemd units
└── benchmarks/                       # Скрипты доказательств: 8x vLLM fork, PyTorch move, negative tests
```

---

## 3. Детальная проработка ядра: патч `nvidia-uvm.ko`

База: релизный тег **`NVIDIA/open-gpu-kernel-modules`** (**R570 / R580**, нативная поддержка Turing/Ampere/Ada/Hopper/Blackwell и ядра Linux 6.17–6.18+).

### 3.1. Главные проектные решения

1. **Гранулярность CoW = 64 KiB (`UVM_PAGE_SIZE_64K`):**
   - Нативный размер PTE для VRAM в GPU MMU NVIDIA.
   - В каждом `uvm_va_block_t` размером 2 MiB (`UVM_CHUNK_SIZE_MAX`) всего **32 страницы по 64 KiB** (помещается в стандартный `uvm_page_mask_t`).
   - В 16 раз меньше прерываний GPU MMU при записи в KV-cache/активации, а копирование 64 KiB Copy Engine внутри VRAM занимает ~**0.5–1.5 мкс**.
2. **Обход 1-to-1 reverse-map `uvm_gpu_chunk_t`:**
   - В стоковом `nvidia-uvm.ko` (`uvm_pmm_gpu.h`) физический `uvm_gpu_chunk_t` ссылается ровно на один `uvm_va_block_t` (нужно для eviction).
   - **Решение:** при `UVM_VIRTAX_FREEZE` замороженные 64 KiB чанки переходят во владение неизменяемого объекта `uvm_cow_layer_t` и помечаются флагом **`is_cow_pinned = 1`** (исключаются из PMM eviction, `uvm_pmm_gpu_mark_root_chunk_unused` не вызывается). Освобождение VRAM происходит детерминированно по `kref_put(&layer->kref)` (при `hibernate` или удалении `Point`).
   - Это исключает гонки с eviction path и позволяет 8+ разным `uvm_va_space_t` безопасно отображать один и тот же физический адрес `chunk->address` с `UVM_PROT_READ_ONLY`.
3. **Устранение невосстановимых Copy Engine faults:**
   - Записи от **SM** (`cuLaunchKernel`, `cuGraphLaunch`, cuBLAS, FlashAttention, Triton) порождают **Replayable Page Faults** (возобновляемые).
   - Записи от **Copy Engine** (`cuMemcpyHtoD`, `cuMemcpyDtoD`, `cuMemsetD*`) порождают **Non-Replayable Faults** (убивают канал).
   - **Решение:** перед любой CE-записью (`HtoD`/`DtoD`/`Memset`, а также перед `cuGraphLaunch` для статических memcpy/memset-узлов графа) `uvm-gpu-exec` вызывает быстрый ioctl **`UVM_VIRTAX_PREBREAK_COW(dst_va, size)`**. Если страницы уже приватные — вызов возвращается за ~1 мкс; если общие — CoW разрывается заранее до запуска CE.
4. **Строгий порядок блокировок (без дедлоков):**
   ```text
   va_space->lock (READ)  -->  va_block->lock  -->  cow_registry_lock (только lookup/insert)
   ```
   `uvm_cow_layer_t` после создания **строго неизменяем (immutable)** — читать `layer->chunks[idx]` в обработчике page fault можно вообще без блокировок, достаточно держать `kref` на слой (который уже держит `va_block->cow_backing`).

### 3.2. Изменения в файлах `kernel-open/nvidia-uvm/`

1. **`uvm_pmm_gpu.h` / `uvm_pmm_gpu.c`**:
   - В `struct uvm_gpu_chunk_struct` добавить бит `bool is_cow_pinned : 1;`.
   - В eviction-сканере PMM пропускать чанки с `is_cow_pinned == 1`.
2. **`uvm_va_block.h`**:
   - В `struct uvm_va_block_struct` добавить поля:
     ```c
     struct uvm_cow_layer *cow_backing;         // Immutable слой-родитель (держит kref)
     uvm_page_mask_t cow_shared_mask;           // 1 = страница ссылается на shared RO чанк из cow_backing
     uvm_page_mask_t cow_dirty_mask;            // 1 = страница была записана с последнего FREEZE
     bool cow_managed;                          // 1 = блок участвует в UVM-Virtax CoW
     ```
3. **`uvm_va_block.c` (горячий путь — `uvm_va_block_service_locked`):**
   - Внутри `uvm_va_block_service_locked()` (вызывается из `service_fault_batch_block_locked()` в `uvm_gpu_replayable_faults.c`), **до** стандартной логики миграции CPU↔GPU:
     ```c
     if (va_block->cow_managed) {
         uvm_page_mask_t write_faults;
         // Собираем все страницы блока, на которые пришёл WRITE / ATOMIC fault
         uvm_page_mask_and(&write_faults, &service_context->block_context->faults.write_fault_mask,
                           &va_block->cow_shared_mask);
         if (!uvm_page_mask_empty(&write_faults)) {
             status = uvm_virtax_cow_break_pages_locked(gpu, va_block, &write_faults, block_retry);
             if (status != NV_OK)
                 return status;
         }
     }
     ```
   - Функция **`uvm_virtax_cow_break_pages_locked()`**:
     1. Для каждой страницы `page_idx` в `write_faults` выделяет новый приватный 64 KiB чанк (`uvm_pmm_gpu_alloc_user(..., UVM_PAGE_SIZE_64K)`).
     2. Находит физический адрес исходного RO-чанка `src_phys` по цепочке `va_block->cow_backing` (`uvm_virtax_layer_lookup_chunk(layer, block_idx, page_idx)`).
     3. Запускает аппаратный device-to-device Copy Engine DMA:
        ```c
        uvm_push_begin_acquire(gpu->channel_manager, UVM_CHANNEL_TYPE_GPU_INTERNAL, &tracker, &push, "virtax_cow");
        gpu->parent->ce_hal->memcopy(&push, dst_phys_addr, src_phys_addr, UVM_PAGE_SIZE_64K);
        uvm_push_end(&push);
        ```
     4. Ожидает завершения CE DMA (`uvm_tracker_add_push_safe(&va_block->tracker, &push)`), заменяет запись в `gpu_state->chunks[page_idx]` на новый приватный чанк, сбрасывает бит в `va_block->cow_shared_mask`, выставляет бит в `va_block->cow_dirty_mask`.
     5. Вызывает `uvm_va_block_map(..., UVM_PROT_READ_WRITE_ATOMIC, ...)` + TLB flush.
     6. Возвращает `NV_OK` → штатный `uvm_gpu_replayable_faults.c` отправляет аппаратный **`UVM_GPU_REPLAY_TYPE_START`**, и приостановленный warp продолжает выполнение.
4. **`uvm_ioctl.h` и `uvm.c`**:
   - Регистрация новых ioctl через `UVM_ROUTE_CMD_STACK_INIT_CHECK` (свободные номера, начиная с `UVM_IOCTL_BASE(200)`):

| Ioctl | Аргументы | Действие в `nvidia-uvm.ko` |
|---|---|---|
| `UVM_VIRTAX_ENABLE_COW` | `(base, len, gpu_uuid)` | Помечает UVM-диапазон `cow_managed = 1`, фиксирует резидентность на GPU (64 KiB PTE), выставляет `cow_dirty_mask = all`. |
| `UVM_VIRTAX_FREEZE` | `(base, len, parent_layer_id, &out_layer_id, &out_dirty_pages)` | Под `va_block->lock` переносит все чанки из `cow_dirty_mask` в новый неизменяемый `uvm_cow_layer_t` (`is_cow_pinned = 1`), выставляет `cow_shared_mask |= cow_dirty_mask`, сбрасывает `cow_dirty_mask = 0`, перемапливает PTE в `UVM_PROT_READ_ONLY` + TLB flush. **0 байт копирования.** |
| `UVM_VIRTAX_CLONE` | `(base, len, layer_id)` | В новом `uvm_va_space_t` (нового `uvm-gpu-exec`) привязывает `va_block->cow_backing = layer` (`kref_get`), записывает физические адреса чанков из цепочки слоёв прямо в GPU page tables с **`UVM_PROT_READ_ONLY`**, выставляет `cow_shared_mask`. **0 MiB новой VRAM.** |
| `UVM_VIRTAX_PREBREAK_COW` | `(base, len)` | Вызывает `uvm_virtax_cow_break_pages_locked()` для всех `cow_shared_mask` страниц диапазона до старта CE (`cuMemcpyHtoD`/`DtoD`/`Memset`). |
| `UVM_VIRTAX_GET_DIRTY` | `(base, len, user_bitmap_ptr, &count)` | Отдаёт битовую карту страниц, изменённых с последнего `FREEZE` (для мониторинга и выбора стратегии pre-copy). |
| `UVM_VIRTAX_READ_LAYER` | `(layer_id, page_indices[], count, host_pinned_buf)` | По неизменяемому `layer_id` копирует батч 64 KiB чанков через `ce_hal->memcopy` в host-буфер (для выгрузки в S3/pool при hibernate или стриминга при move). Не блокирует работающую VM. |
| `UVM_VIRTAX_POPULATE_LAYER` | `(parent_layer_id, page_indices[], count, host_pinned_buf, &out_layer_id)` | Создаёт новый неизменяемый `uvm_cow_layer_t` на целевом воркере и заливает 64 KiB чанки из host-буфера в VRAM через CE DMA (для `wake` и `move`). |
| `UVM_VIRTAX_RELEASE_LAYER` | `(layer_id)` | Делает `kref_put(&layer->kref)`; при достижении 0 снимает `is_cow_pinned` и возвращает все 64 KiB чанки в PMM GPU (VRAM падает до `0 MiB`). |
| `UVM_VIRTAX_STATS` | `(&stats_struct)` | Возвращает точную статистику ядра: `physical_vram_bytes`, `logical_vram_bytes`, `cow_fault_count`, `cow_dma_bytes`, `active_layers` — независимое доказательство для демо и тестов. |

---

## 4. Детальная проработка гостевой стороны (`libcuda.so.1`, `cuGetExportTable`, `guest-service`)

### 4.1. Прозрачная подмена драйвера внутри VM

В образе `oci`-машины системные `/usr/lib/x86_64-linux-gnu/libcuda.so.1` и `libnvidia-ml.so.1` заменяются нашими библиотеками (через `/etc/ld.so.preload` или путь загрузчика). Виртуальные PCIe-устройства `/dev/nvidia0` внутри VM не нужны — немодифицированные PyTorch, vLLM, Triton, FlashAttention, llama.cpp и `nvidia-smi` работают поверх нашего shim.

### 4.2. Перехват `cuGetExportTable` (ключевой узел совместимости с PyTorch 2.x)

`libcudart.so` вызывает `cuGetExportTable(&ppExportTable, &exportTableId)` для получения таблиц внутренних коллбеков (регистрация fatbin, context TLS, runtime hooks).

- **Процедура верификации в Day 1:** на bare-metal с целевыми версиями PyTorch 2.x + vLLM + FlashAttention + llama.cpp прогоняется лёгкий `LD_PRELOAD`-трассировщик поверх реального `libcuda.so.1`, печатающий **точный список** всех вызванных `cu*` функций, `cuGetProcAddress_v2` имён и `cuGetExportTable` UUID + индексов функций.
- В `guest/libcuda-shim/src/export_table.rs` реализуются статические таблицы C-трамплинов для каждого реально используемого UUID (как правило 4–6 UUID: `CudartInterface`, `ContextLocalStorage`, `RuntimeModuleLoading`, `ToolsRuntimeCallbackHooks`). Сырые указатели на хостовые функции никогда не утекают в гостя.
- **Жёсткое правило:** любой неизвестный UUID или необработанный слот таблицы возвращает явную ошибку + подробный лог с hex-UUID и backtrace (никаких скрытых падений по нулевому указателю).

### 4.3. Сетевой RPC-протокол (высокая пропускная способность + прозрачный `move`)

Гость общается с `10.64.255.200:9400` по бинарному фреймированному TCP-протоколу (`TCP_NODELAY`, `SO_SNDBUF`/`SO_RCVBUF = 16 MiB`):

```text
Frame Header (24 bytes):
  u32 magic      = 0x55564D58 ("UVMX")
  u16 opcode     (enum CudaOp: LaunchKernel, MemAlloc, MemcpyHtoD, GraphLaunch, ...)
  u16 flags      (FLAG_ASYNC | FLAG_REQUIRES_ACK | FLAG_RESUME_HANDOVER)
  u64 session_id (генерируется при cuInit, сохраняется при move, меняется при fork)
  u64 seq_no     (строго монотонный номер операции в сессии)
  u32 payload_len
  u32 crc32c     (опционально в debug/verify режиме)
```

- **Асинхронный конвейер (pipelining):** вызовы `cuLaunchKernel`, `cuGraphLaunch`, `cuEventRecord`, `cuMemcpyHtoDAsync`, `cuMemcpyDtoDAsync` отправляются с `FLAG_ASYNC` **без ожидания ответа** (окно до 256 незавершённых вызовов). Блокировка происходит только на реальных точках синхронизации (`cuStreamSynchronize`, `cuCtxSynchronize`, `cuEventSynchronize`, `cuMemcpyDtoH`, `cuMemAlloc`). Это скрывает RTT виртуализированной сети и даёт **92–98% от нативной скорости GPU**.
- **Идемпотентный реконнект при `vx machine move`:**
  1. Клиент держит кольцевой буфер последних незаакнутых фреймов (`last_acked_seq + 1 .. current_seq`; `gpud` шлёт компактный `ACK(last_executed_seq)` каждые 16 фреймов или 5 мс).
  2. Когда `vx machine move` переключает VM на Worker B, следующий TCP-пакет на `10.64.255.200:9400` получает `RST` от Worker B (у него нет старого TCP-сокета).
  3. `transport.rs` перехватывает `ECONNRESET`/`EPIPE` внутри себя, мгновенно переподключается к `10.64.255.200:9400` и шлёт **`OP_HANDOVER_RESUME(session_id, last_acked_seq)`**.
  4. Worker B дотягивает финальную дельту с Worker A, проигрывает (если нужно) оставшиеся фреймы с `seq > worker_a_last_seq` и возвращает ответ. **PyTorch и vLLM не замечают смену физического сервера и GPU.**

### 4.4. Обработка `cuMemAllocHost` / `cuMemHostRegister` (Pinned Host Memory)

- Внутри гостя `cuMemAllocHost` выделяет выровненную анонимную RAM (`posix_memalign`) и регистрирует диапазон в локальной таблице.
- При `cuMemcpyHtoDAsync(dst, src, size, stream)` байты `src` копируются в исходящий RPC-поток (для буферов >1 MiB стримятся чанками по 256 KiB); при `cuMemcpyDtoHAsync` `dst` заполняется из входящего потока до возврата из `cuStreamSynchronize` / `cuEventSynchronize`.
- Для `CU_MEMHOSTALLOC_DEVICEMAP` (`cuMemHostGetDevicePointer`): выделяется теневая страница на GPU + синхронизация на барьерах запуска/синхронизации ядра.

### 4.5. Guest Service (`[[cluster.guest_services]]`) и трюк с `gpu_checkpoint_id`

В `cluster.toml` регистрируется guest-сервис `uvm-virtax-guest` с хуками `hooks = ["before-capture", "after-start-from-point", "after-wake"]`:

- **`before-capture`** (бюджет virtax — 5 с; реальное время — **15–40 мс**):
  1. По локальному сокету `/run/uvm-virtax/quiesce.sock` ставит барьер на все процессы с `libcuda-shim` (дожидается отправки текущих in-flight фреймов и паркует новые вызовы на мьютексе).
  2. Шлёт `OP_PREPARE_CHECKPOINT(session_id)` на `uvm-virtax-host` → `gpud` вызывает `cuCtxSynchronize()` + `UVM_VIRTAX_FREEZE` для всех аллокаций сессии → возвращает новый **`gpu_checkpoint_id`**.
  3. **Трюк обхода отсутствия lineage (`#3067`):** `uvm-virtax-guest` сохраняет `gpu_checkpoint_id` в RAM `libcuda-shim` и в `/run/uvm-virtax/checkpoint.json` прямо перед возвратом `OK` из хука. Каждый форк автоматически наследует этот `gpu_checkpoint_id` в своей замороженной памяти.
  4. **Защита родителя после capture:** после `before-capture` virtax ставит VM на паузу, снимает `Point`, и в **родителе** делает `resume` (не вызывая `after-start-from-point`). Фоновый поток `uvm-virtax-guest` держит `quiesce_lock` до сигнала `UNQUIESCE` от `gpud` (приходит сразу после завершения capture в `Cluster/Events`, ~10–50 мс). Форк получает **новый IP-адрес и новый `machine_id`**, поэтому никогда не примет `UNQUIESCE` родителя — у него гарантированно первым срабатывает `after-start-from-point`.
- **`after-start-from-point`**:
  1. Читает унаследованный `gpu_checkpoint_id` из `/run/uvm-virtax/checkpoint.json`.
  2. Подключается к `10.64.255.200:9400` (`WhoIs` определяет новый `machine_id` форка), шлёт `OP_RESTORE_FORK(gpu_checkpoint_id)` → получает новый `session_id`.
  3. Переключает `libcuda-shim` на новый `session_id` и снимает `quiesce_lock`.
- **`after-wake`**:
  1. Шлёт `OP_RESTORE_WAKE(gpu_checkpoint_id)` на текущий воркер (тот же или новый) → воркер подтягивает слои из пула (если не локально), поднимает `uvm-gpu-exec` по тем же `CUdeviceptr`, снимает `quiesce_lock`.

---

## 5. Детальная проработка хостовой стороны (`host-service`, `gpud`, `gpu-exec`)

### 5.1. Интеграция со стоковым `virtax` 0.1.27 (`cluster.toml`)

```toml
[[cluster.host_services]]
name = "uvm-virtax-host"
at = "10.64.255.200"
image = "ghcr.io/<org>/uvm-virtax-host:latest"
command = ["/bin/uvm-virtax-host"]
[cluster.host_services.variables]
GPUD_ADDR = "127.0.0.1:9401"
GPUD_TOKEN = "<shared-worker-secret>"

[[cluster.guest_services]]
name = "uvm-virtax-guest"
image = "ghcr.io/<org>/uvm-virtax-guest:latest"
command = ["/bin/uvm-virtax-guest"]
hooks = ["before-capture", "after-start-from-point", "after-wake"]
```

`uvm-virtax-host` работает строго в песочнице пользователя `virtax-uvm-virtax-host` (без root и без `/dev/nvidia*`), принимает `--listen=10.64.255.200`, `--worker=<sock>`, авторизовывает каждое входящее TCP-соединение вызовом `virtax.cluster.Hosted/WhoIs(peer_ip)` и прозрачно пробрасывает фреймы в локальный `uvm-virtax-gpud` (`127.0.0.1:9401`) с тегом `machine_id`.

### 5.2. `uvm-gpu-exec` — исполнитель контекста и сохранение точных `CUdeviceptr`

- **1 процесс `uvm-gpu-exec` = 1 VM** (полная изоляция отказов и своё 48-битное VA-пространство).
- В пуле заранее держатся 2 прогретых запасных процесса `uvm-gpu-exec`:
  1. Уже вызваны `cuInit(0)` и создан `CUcontext` (убирает ~200 мс холодной инициализации CUDA с критического пути форка).
  2. Зарезервирована детерминированная UVM-арена фиксированного размера (например, 32 GiB начиная с `0x0000_5000_0000_0000`, `mmap(..., MAP_FIXED_NOREPLACE, uvm_fd, 0)` / `cuMemAddressReserve` + `UVM_VIRTAX_ENABLE_COW`).
  3. **Единый аллокатор для всех CUDA memory API:** `cuMemAlloc`, `cuMemAllocPitch`, `cuMemAllocAsync` (stream-ordered pools PyTorch) и `cuMemCreate`/`cuMemMap` все обслуживаются нашим детерминированным slab/freelist-аллокатором внутри этой фиксированной 64 KiB-выровненной UVM-арены. Каждый указатель `CUdeviceptr` в тензорах PyTorch, KV-cache vLLM и CUDA Graphs остаётся **побитно неизменным** после `fork`, `wake` и `move`.
- **Replay-лог состояния контекста (`gpu_state.pb`):**
  - **Модули / fatbins / `cuLibraryLoadData`:** сырой бинарник хэшируется (`BLAKE3`) и кэшируется локально + в S3/pool; в `gpu_state.pb` хранится только `(mod_id, blake3_hash)` и маппинг `(func_id -> mod_id, symbol_name)`.
  - **Аллокации:** `(alloc_id, exact_va, size, current_layer_id)`.
  - **Streams & Events:** `(stream_id, flags, priority)`, `(event_id, flags)`.
  - **CUDA Graphs (критично для vLLM):** перехватываются `cuStreamBeginCapture` / `cuStreamEndCapture` / `cuGraphAdd*Node` / `cuGraphInstantiate` / `cuGraphExecUpdate`. В `gpu_state.pb` хранится полная структура DAG узлов с точными `func_id`, сетками и сырыми байтами аргументов ядра (внутри которых лежат неизменные `CUdeviceptr`). При `fork`/`wake`/`move` граф пересоздаётся за ~5–15 мс, и `cuGraphLaunch` продолжает работать без ошибок.

### 5.3. `uvm-virtax-gpud` — граф слоёв, S3/pool и Live Migration

1. **Контентно-адресуемое хранилище 64 KiB чанков (дедупликация + сжатие):**
   - При выгрузке слоя (`hibernate` или фоновый аплоад `Point`) каждый 64 KiB чанк сжимается `zstd -1` (>1.5 GB/s на многоядерном CPU, веса FP16/BF16 и нули жмутся в 1.3–5×) и сохраняется в общий пул (S3/MinIO или общий NVMe-oF/NFS) под ключом `chunks/<blake3>`.
   - Если оба воркера уже запускали модель, базовые веса вообще не пересылаются по сети при `move` или `wake`.
2. **Жизненный цикл `hibernate` → `0 MiB`:**
   - `gpud` держит открытый стрим `virtax.control.cluster.Cluster/Events(follow=true)`.
   - Когда `machinePhase` переходит в `PHASE_HIBERNATED` (или `PHASE_STOPPED`):
     1. Ждёт завершения выгрузки грязных слоёв в пул (через `UVM_VIRTAX_READ_LAYER`).
     2. Завершает `uvm-gpu-exec` этой машины.
     3. Вызывает `UVM_VIRTAX_RELEASE_LAYER` для слоёв, на которые больше нет живых ссылок.
     4. Если это последняя активная VM на GPU — **`nvidia-smi` показывает ровно `0 MiB`**.
3. **Протокол Live GPU Migration (на стандартной команде `vx machine move "$M" --to worker-2 --wait`):**
   - **Обнаружение старта:** `gpud` на обоих воркерах замечает начало переезда (через `Cluster/Events` + polling `Machine/Get` поля `moving_to` при событиях машины).
   - **Фаза 1 — Pre-Copy раунды (параллельно с pre-copy RAM самого virtax):**
     - `Worker A`: вызывает `UVM_VIRTAX_FREEZE` (~5 мс) → отправляет на `Worker B:9402` манифест `gpu_state.pb` + список `blake3` чанков (пропуская уже имеющиеся у B) по 8 параллельным TCP/RDMA потокам.
     - `Worker B`: берёт прогретый `uvm-gpu-exec`, загружает модули/CUDA Graphs, заливает полученные чанки в VRAM через `UVM_VIRTAX_POPULATE_LAYER`.
     - Повторяется каждые ~150 мс: каждый следующий `FREEZE` отправляет только маленькую дельту изменённых страниц KV-cache / градиентов (5–40 MiB), пока VM продолжает работать на `Worker A`.
   - **Фаза 2 — Финальный Switchover (<100 мс паузы):**
     - Virtax переключает VM на `Worker B` (~31 мс паузы CPU).
     - `Worker B` получает либо `OP_HANDOVER_RESUME(session_id, last_acked_seq)` от переподключившегося гостя, либо событие завершения `move` из `Cluster/Events`.
     - `Worker B` делает 1-RTT вызов `GRPC_FINAL_HANDOFF(machine_id, last_acked_seq)` на `Worker A`:
       1. `Worker A` дожидается завершения in-flight GPU-работы до `last_acked_seq`, вызывает финальный `UVM_VIRTAX_FREEZE` и шлёт финальную дельту (обычно 2–15 MiB -> ~10–30 мс на 10GbE).
       2. `Worker B` применяет финальную дельту через `UVM_VIRTAX_POPULATE_LAYER` + `UVM_VIRTAX_CLONE`, переигрывает фреймы с `seq > worker_a_last_seq` и возвращает ответ гостю.
       3. `Worker B` подтверждает `HANDOFF_COMMITTED` → `Worker A` завершает `uvm-gpu-exec` и вызывает `UVM_VIRTAX_RELEASE_LAYER` (`nvidia-smi` на Server A обнуляется до `0 MiB`).
   - **Обработка отмены (`calledOff` / `vx machine back`):**
     - Пока `Worker B` не прислал `HANDOFF_COMMITTED`, `Worker A` **не** уничтожает `uvm-gpu-exec` и держит свой `uvm_cow_layer` живым. Если `virtax` отменит `move` (`calledOff`) или оператор вызовет `vx machine back`, VM мгновенно продолжит на `Worker A` без потерь, а `Worker B` освободит предзагруженные слои по таймауту.
   - *(Опционально — CLI `uvm-vx move`)*: позволяет заранее прогреть GPU pre-copy раунды до запуска `vx machine move` на огромных моделях (40+ GiB), чтобы GPU и CPU сошлись в финальную паузу одновременно.

---

## 6. Требования к инфраструктуре и стенду

| Компонент | Требование |
|---|---|
| **Серверы** | **2× bare-metal Linux x86-64** (или 2× cloud VM с рабочим nested KVM + PCIe passthrough GPU, напр. GCP `g2-standard-8` с **NVIDIA L4 24 GiB** + nested virtualization, либо 2× bare-metal с RTX 4090 / A10 / L40S / A100) |
| **Ядро хоста** | **Linux 6.17+** (требование `virtax` 0.1.27, с `CONFIG_NF_CT_NETLINK`, `/dev/kvm`, `linux-headers` для сборки DKMS `nvidia-uvm.ko`) |
| **GPU-архитектура** | **NVIDIA Turing / Ampere / Ada / Hopper / Blackwell** (обязательна поддержка `open-gpu-kernel-modules` и GPU MMU Replayable Page Faults; Pascal/Volta не подходят) |
| **Драйвер NVIDIA** | `NVIDIA/open-gpu-kernel-modules` R570+ (собирается из исходников за ~45 с через `make modules -j$(nproc)`) + соответствующий userspace `libcuda.so.1` на хосте |
| **Сеть между воркерами** | 10–25 GbE (или RDMA) между Worker A и Worker B для суб-100мс финальной дельты |
| **Хранилище кластера** | Стоковый кластер `virtax` 0.1.27 на 2 воркера (MinIO/S3 или NVMe-oF пул; тот же S3/MinIO бакет используется для BLAKE3+Zstd 64 KiB VRAM-чанков) |
| **CI на GitHub** | Автоматический CI-прогон на `ubuntu-26.04` (сборка `nvidia-uvm.ko` под заголовки ядра, юнит-тесты протокола, e2e-прогон на стоковом `virtax` 0.1.27 с mock-backend + self-hosted runner на 2× GPU для публичных логов CI) |

---

## 7. Жёсткие Go/No-Go проверки (выполнить ПЕРВЫМИ)

1. **Gate 1 — Аппаратный CoW в `nvidia-uvm.ko` (главный технический риск):**
   - Написать минимальный патч `nvidia-uvm.ko` (`ENABLE_COW`, `FREEZE`, `CLONE`, `cow_break_pages_locked`).
   - Два Linux-процесса на одном GPU: Процесс A аллоцирует 1 GiB, заполняет паттерном, вызывает `FREEZE`; Процесс B делает `CLONE` по тому же VA.
   - Запустить **закрытое ядро `cuBLAS SGEMM` / PyTorch tensor add** в Процессе B поверх shared-буфера.
   - **Критерий успеха:** 0 `CUDA_ERROR_ILLEGAL_ADDRESS`, 100% верный результат матричного умножения в B, байты в A **не изменились**, `nvidia-smi` вырос строго на размер записанного выходного тензора (не на 1 GiB), `UVM_VIRTAX_STATS` показывает точное число 64 KiB CoW-faults.
2. **Gate 2 — Перехват `cuGetExportTable` на реальном PyTorch 2.x + vLLM:**
   - Снять трассу всех `cu*` и `cuGetExportTable` UUID для `torch.matmul`, обучения 10 шагов `ResNet/LoRA` и генерации `vLLM` (с включёнными CUDA Graphs) с 7B/8B моделью.
   - **Критерий успеха:** немодифицированные PyTorch и vLLM работают через `libcuda-shim` → `uvm-gpu-exec` со скоростью >90% от натива и 0 неизвестных export-table UUID.
3. **Gate 3 — `before-capture` → 8× `fork` на одном 24 GiB GPU под `virtax` 0.1.27:**
   - В `oci`-машине загружена Llama-3-8B (FP16, ~16 GiB VRAM) → `vx machine capture` → 8 форков с разными промптами одновременно.
   - **Критерий успеха:** все 8 форков одновременно стримят корректные ответы, суммарная VRAM в `nvidia-smi` **~18–20 GiB** вместо 128 GiB, время форка <400 мс.
4. **Gate 4 — Живой `vx machine move` посреди PyTorch training + vLLM stream:**
   - Во время непрерывной генерации токенов и цикла обучения PyTorch выполняется штатный `vx machine move "$M" --to worker-2 --wait`.
   - **Критерий успеха:** 0 потерянных токенов, 0 NaN в loss, 0 обрывов клиентского HTTP/SSE-соединения, `nvidia-smi` на Worker A падает до `0 MiB`, пауза генерации <150 мс.

---

## 8. Набор доказательств (Proof) и бенчмарков для судей

В папке `results/` репозитория сохраняются сырые логи, CSV/JSON-замеры и негативные контроли:

1. **Масштаб CoW-форков (1 → 8 → 16 форков Llama-3-8B на ОДНОЙ 24 GiB карте):**
   - `logical_vram` (128–256 GiB) vs реальный `nvidia-smi` `used.memory` (~18–22 GiB) + счётчики `UVM_VIRTAX_STATS` (`cow_fault_count`, `cow_dma_bytes`, латентность одного 64 KiB fault p50/p99 в мкс).
   - Сравнение времени форка (~250 мс) vs холодный старт vLLM (~28 с).
2. **Стресс-тест изоляции памяти (Negative Control):**
   - 8 форков одновременно выполняют агрессивную запись случайных паттернов и `cuBLAS` поверх общих тензоров → побайтная проверка SHA-256 всех 8 форков и родителя: **0 перекрёстных порч / 1000 раундов**.
   - Негативный контроль: преднамеренное отключение `UVM_VIRTAX_PREBREAK_COW` или `UVM_PROT_READ_ONLY` немедленно ловится тест-харнесом.
3. **Hibernate → `0 MiB` → Wake (100 циклов подряд):**
   - Лог `nvidia-smi --query-gpu=memory.used` с временными метками (`16 420 MiB → 0 MiB → 16 420 MiB`).
   - Побитовое сравнение весов модели и кривой loss PyTorch до/после `hibernate`/`wake` (0 расхождений vs непрерывный эталон).
4. **Live GPU Migration (`vx machine move` — 50+ последовательных переездов A ↔ B):**
   - Под непрерывным SSE-стримом vLLM (внешний клиент меряет inter-token latency p50/p95/p99 и считает обрывы: **0 обрывов, 0 потерянных токенов**) и под обучением PyTorch (**0 NaN, bit-exact loss vs reference**).
   - **Тест отмены (`calledOff` / `vx machine back`):** разрыв сети миграции в середине pre-copy → VM без сбоев продолжает на Worker A.
   - *(Опциональный бонус при наличии 2 разных моделей GPU)*: живой `vx machine move` между разными архитектурами NVIDIA (например, L4 → RTX 4090 / A100).
5. **Overhead на стационарной нагрузке (A/B на одном сервере):**
   - Токенов/с vLLM и итераций/с PyTorch: bare metal vs `UVM-Virtax` (включая цену CoW-разрыва на первом батче после форка).
6. **Честный раздел `Limitations` в README:**
   - Требуются Turing+ GPU с open-kernel `nvidia-uvm.ko` (не работает на Pascal/Volta или закрытом проприетарном модуле).
   - Multi-GPU NCCL / NVLink P2P IPC внутри одной VM не входит в v1 (1 логический GPU на VM, но много VM на 1 GPU и миграция между серверами).
   - `efi`-машины без `guest-service` работают в режиме `move` и steady-state, но для `capture`/`fork` им нужен гостевой демон-триггер quiesce.
   - При создании сотен долгоживущих форков с полностью переписанными весами старые `is_cow_pinned` слои держат VRAM до `hibernate` или удаления `Point`.

---

## 9. Сценарий 3-минутного видео (без слайдов, 100% живая система)

**Раскладка экрана (4-панельный сплит):**
- Верх-лево: терминал управления `vx` + счётчик `UVM_VIRTAX_STATS`.
- Верх-право: живой `nvidia-smi` на **Worker A** и **Worker B** рядом (`watch -n 0.2`).
- Низ-лево: 8 живых панелей вывода vLLM / график loss PyTorch.
- Низ-право: клиентский монитор TCP/SSE (inter-token latency, 0 ошибок).

**Тайминг:**
- **0:00 – 0:20 (Постановка):** 100% стоковый кластер `virtax` 0.1.27 (`vx cluster version`), два GPU-воркера, загружена немодифицированная **Llama-3-8B (vLLM с CUDA Graphs, ~16 GiB VRAM)** на Worker A.
- **0:20 – 1:05 (8× CoW VRAM Fork на одной 24 GiB карте):** `vx machine capture` (~25 мс) → цикл `vx machine create --from-point` × 8. Все 8 VM за <1 с одновременно стримят ответы на разные промпты (включая дообучение LoRA в одной из копий). В `nvidia-smi` Worker A: **~18.5 GiB вместо 128 GiB**, рядом в `UVM_VIRTAX_STATS` тикают реальные 64 KiB hardware Replayable Page Faults и Copy Engine DMA CoW.
- **1:05 – 1:40 (Hibernate в `0 MiB` → Wake):** Запущено обучение PyTorch → `vx machine hibernate` → `nvidia-smi` падает до **`0 MiB`** → `vx machine wake` → обучение продолжается ровно со следующего шага, кривая loss гладкая.
- **1:40 – 2:35 (Кульминация — живой `vx machine move`):** Прямо посреди живого стрима токенов vLLM и шага обучения PyTorch выполняется стандартная команда **`vx machine move "$M" --to worker-b --wait`**. На Worker B растёт pre-copy VRAM, короткая ~80 мс пауза переключения — **Worker A падает до `0 MiB`**, Worker B подхватывает 100% нагрузки, стрим токенов и кривая loss идут дальше **без единого обрыва и потерянного токена**.
- **2:35 – 3:00 (Доказательство и итоги):** Сводная таблица 50 переездов, 1000 раундов изоляции (0 порч), ссылка на CI и патч `nvidia-uvm.ko`.

---

## 10. Порядок реализации

1. **Организационная проверка (до кода):** уточнить в `#virtax-hackathon` в Discord допустимость страны для банковского перевода (см. [HACKATHON.md](HACKATHON.md)) и зарегистрировать команду на `https://virtax.dev/hackathon/#register`.
2. **Этап 1 — Ядро (`kernel-patch/`):** собрать стоковый `open-gpu-kernel-modules` DKMS на сервере → добавить `uvm_virtax_cow.{h,c}` (все 8 ioctl + хук в `uvm_va_block_service_locked` + `is_cow_pinned` в PMM) → пройти **Gate 1**.
3. **Этап 2 — Исполнитель и перехват (`host/gpu-exec/` + `guest/libcuda-shim/`):** снять трассу `cu*` и `cuGetExportTable` на PyTorch 2.x + vLLM → реализовать фиксированную UVM-арену, `PREBREAK_COW`, replay-лог (включая CUDA Graphs), `libnvml-shim` и pipelined RPC с `seq_no` → пройти **Gate 2**.
4. **Этап 3 — Интеграция со стоковым `virtax` 0.1.27 (`host/host-service/`, `host/gpud/`, `guest/guest-service/`):** подключить `Hosted/WhoIs`, все 3 хука (`before-capture`, `after-start-from-point`, `after-wake`), `gpu_checkpoint_id`, пул прогретых `uvm-gpu-exec` и S3/MinIO BLAKE3+Zstd chunk store → пройти **Gate 3**.
5. **Этап 4 — Live GPU Migration (`host/gpud/src/migration.rs` + `transport.rs`):** подключить `Cluster/Events` watcher, pre-copy раунды `:9402`, прозрачный reconnect + `OP_HANDOVER_RESUME` + `GRPC_FINAL_HANDOFF` + rollback при `calledOff` → пройти **Gate 4**.
6. **Этап 5 — Proof, CI и видео:** прогнать весь пакет стресс-тестов (1000 раундов изоляции, 100 hibernate, 50 live moves, A/B overhead), сохранить сырые логи в `results/`, настроить CI + записать 3-минутное видео, оформить README и отправить заявку на `https://virtax.dev/hackathon/submit/`.
