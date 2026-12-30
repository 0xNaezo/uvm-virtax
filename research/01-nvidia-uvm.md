# CoW VRAM в nvidia-uvm.ko: проверка спецификации по исходникам

Источник: `open-gpu-kernel-modules` 610.57.04 (commit e4a5faa), каталог `kernel-open/nvidia-uvm/`. Все ссылки `file:line` относятся к нему, если не указано иное. RM-файлы (`nv_gpu_ops.c`, `osapi.c`, `phys_mem_allocator.c`) взяты из того же коммита через `git show`.

Метод: только чтение. Ничего не собиралось и не запускалось, железа не было. R570/R580 не проверялись: имена и строки ниже гарантированы только для 610.57.04.

Метки: **ПОДТВЕРЖДЕНО** (видно в коде), **НЕВЕРНО** (код говорит обратное), **НЕ ПРОВЕРИТЬ БЕЗ ЖЕЛЕЗА**, **ОЦЕНКА** (мое инженерное суждение).

## Вердикт

Идея реализуема: UVM уже умеет ставить RO-PTE на GPU, ловить запись как восстановимый fault и обслуживать ее в `uvm_va_block_service_locked` (так работает read duplication). Дизайн из `UVM-VIRTAX.md` в написанном виде не соберется и не заработает: 64-KiB модель чанков, поля масок, нумерация ioctl и способ создания арены не соответствуют коду. Рабочий вариант проще: гранулярность 2 MiB, один refcount в чанке, 2 ioctl вместо 9, без слоев, реестра и PREBREAK.

Два условия, которые решают судьбу проекта и лежат вне ядра: (1) примет ли закрытая `libcuda` указатели из managed-диапазона с нужным VA; (2) хватит ли скорости managed memory. Проверять до написания патча.

---

## (а) Утверждения спецификации

| # | Утверждение (строка UVM-VIRTAX.md) | Вердикт | Где видно | Правильно так |
|---|---|---|---|---|
| 1 | Запись SM в RO-страницу дает восстановимый replayable fault (:60) | ПОДТВЕРЖДЕНО по коду; финально – на железе | `uvm_turing_fault_buffer.c:499-500` (RO_VIOLATION → `UVM_FAULT_TYPE_WRITE`); `uvm_hal_types.h:326-354` (WRITE ниже `UVM_FAULT_TYPE_FATAL`); `uvm_gpu_replayable_faults.c:900` | Фатальность дают тип fault и логические права (`uvm_va_block_check_logical_permissions`, `uvm_va_block.c:12023`), а не текущий PTE |
| 2 | Реплей: `UVM_GPU_REPLAY_TYPE_START` (:60, :176) | НЕВЕРНО (имени нет) | `uvm_hal_types.h:507` | `UVM_FAULT_REPLAY_TYPE_START`; слать самим не надо, это делает штатный обработчик |
| 3 | В va_block 32 страницы по 64 KiB, влезает в `uvm_page_mask_t` (:121) | НЕВЕРНО | `uvm_va_block_types.h:43-53, 77-80` | `uvm_page_mask_t` – 512 бит, страница = `PAGE_SIZE` (4 KiB на x86). 32 – это число big PTE в отдельной маске `big_ptes` |
| 4 | `gpu_state->chunks[page_idx]` – чанк 64 KiB (:173-174) | НЕВЕРНО | `uvm_va_block.c:1012-1175` | У полного 2-MiB блока ровно один элемент `chunks[0]` размером 2 MiB. 64K/4K-чанки бывают только у неполных, невыровненных и HMM-блоков |
| 5 | Чанк ссылается ровно на один va_block (:124) | ПОДТВЕРЖДЕНО | `uvm_pmm_gpu.h` (поле `va_block` в `uvm_gpu_chunk_struct`), `uvm_pmm_gpu.c:664-678` | Для KERNEL-чанков `va_block` всегда NULL |
| 6 | Флаг `is_cow_pinned` + пропуск в eviction (:125, :140-141) | НЕВЕРНО как решение (лишнее) | `uvm_pmm_gpu.c:1382-1400, 1500-1520` | Тип `UVM_PMM_GPU_MEMORY_TYPE_KERNEL` уже исключен из eviction. Просто «запиненный» USER-чанк опасен: `uvm_pmm_gpu.c:1536-1546` при `pinned_count > 0` возвращает «повтори» вместо NO_MEMORY, то есть бесконечный цикл при OOM |
| 7 | `uvm_pmm_gpu_mark_root_chunk_unused` не вызывается (:125) | НЕВЕРНО | `uvm_va_block.c:3388, 3416`, `12215-12223` | Вызывается при любой смене residency. Нужна проверка в `root_chunk_update_eviction_list` (`uvm_pmm_gpu.c:1418`) |
| 8 | Запись Copy Engine дает non-replayable fault, который убивает канал (:128-130) | НЕВЕРНО в части «убивает» | `uvm_gpu_non_replayable_faults.c:73-114, 369-503, 797` | Fault действительно non-replayable, но для managed memory UVM его обслуживает тем же `uvm_va_block_service_locked` (:478) и перезапускает канал («fault and switch»). Канал убивают только при фатальной ошибке |
| 9 | Нужен `PREBREAK_COW` (:131, :185) | НЕВЕРНО для корректности | там же | Возможен позже как оптимизация. Проверить на железе тестом N3 |
| 10 | Точка врезки – `uvm_va_block_service_locked` (:146) | ПОДТВЕРЖДЕНО, но ее мало | `uvm_va_block.c:11968`; вызовы: `uvm_gpu_replayable_faults.c:1577`, `uvm_gpu_non_replayable_faults.c:478`, `uvm_gpu_access_counters.c:1274`, `uvm_va_block.c:12415` | Одна точка не закрывает migrate, prefetch-повышение прав, discard, split, tools-write. Полный список в разделе (б) |
| 11 | `service_context->block_context->faults.write_fault_mask` (:156) | НЕВЕРНО | `uvm_gpu.h:214` | Поле есть только у ATS-контекста. Нужно `service_context->access_type[page] > UVM_FAULT_ACCESS_TYPE_READ` по страницам `per_processor_masks[].new_residency` |
| 12 | `uvm_pmm_gpu_alloc_user(..., UVM_PAGE_SIZE_64K)` под `va_block->lock` (:163) | НЕВЕРНО (сигнатура и блокировка) | `uvm_pmm_gpu.c:628-636`; `uvm_va_block.c:1942-1988` | `(pmm, num_chunks, size, flags, chunks, tracker)`. Под lock блока вытеснять нельзя; брать готовый `block_alloc_gpu_chunk`, он сам отпускает lock и возвращает `NV_ERR_MORE_PROCESSING_REQUIRED` |
| 13 | `uvm_push_begin_acquire(..., UVM_CHANNEL_TYPE_GPU_INTERNAL, ...)`, `ce_hal->memcopy`, `uvm_push_end` (:166-170) | ПОДТВЕРЖДЕНО | `uvm_push.h:247`, `uvm_hal.h:330` | Адреса имеют тип `uvm_gpu_address_t`: брать `uvm_gpu_address_copy(gpu, phys)`, а не сырой физический адрес |
| 14 | «Ожидает CE DMA через `uvm_tracker_add_push_safe`» (:172) | НЕВЕРНО (это не ожидание) | `uvm_tracker.h` | Добавляет зависимость. Ждать на CPU и не нужно: push маппинга возьмет `block->tracker` |
| 15 | Замена чанка и сразу `uvm_va_block_map` (:172-173) | НЕВЕРНО (порядок) | `uvm_va_block.c:7801, 8336` | Сначала снять старые маппинги всего блока, иначе при 2-MiB PTE останутся ссылки на старый физический адрес |
| 16 | Порядок `va_space(READ) → va_block → cow_registry` (:132-136) | ПОДТВЕРЖДЕНО частично | `uvm_lock.h:503-540` | Полностью: `mmap_lock → va_space → va_block → PUSH → PMM → PMA → ROOT_CHUNK`. Два va_space или два va_block одновременно держать нельзя. Реестр не нужен |
| 17 | Свободные номера ioctl с `UVM_IOCTL_BASE(200)` (:178) | НЕВЕРНО | `uvm_test_ioctl.h:36, 1618` | 200–316 заняты тестами, обычные – до 81, 2047 занят. Взять 1000 и 1001 |
| 18 | `UVM_ROUTE_CMD_STACK_INIT_CHECK` (:178) | ПОДТВЕРЖДЕНО | `uvm_api.h:40, 45-113` | Структура ≤ 288 байт, иначе `UVM_ROUTE_CMD_ALLOC_INIT_CHECK`. Обязательно поле `rmStatus` |
| 19 | «8 ioctl» (:401) | НЕВЕРНО | таблица :180-190 | В таблице их 9; достаточно 2 |
| 20 | Арена: `mmap(..., uvm_fd, 0)` (:282) | НЕВЕРНО | `uvm.c:793` | offset обязан равняться VA, флаги `MAP_SHARED`, `PROT_READ\|PROT_WRITE`; иначе `-EINVAL` |
| 21 | Арена через `cuMemAddressReserve` + ENABLE_COW (:282) | НЕВЕРНО | `uvm_va_range.h:71-79` | EXTERNAL-диапазоны (физическая память от RM) не имеют va_block и не поддерживают faulting. Что VMM-память CUDA регистрируется именно так, следует из назначения `UVM_CREATE_EXTERNAL_RANGE`, но `libcuda` закрыта: подтвердить через `strace` ioctl. CoW возможен только на managed-диапазоне |
| 22 | FREEZE копирует 0 байт (:183) | ПОДТВЕРЖДЕНО с оговоркой | `uvm_va_block.c:4918, 8705` | 0 байт, если блок целиком на GPU. Иначе сначала миграция |
| 23 | CLONE тратит 0 MiB (:184) | НЕВЕРНО буквально | – | 0 на данные; page tables нужны, а каждый процесс с CUDA-контекстом занимает свою VRAM (сколько – измерить) |
| 24 | RELEASE: VRAM падает до 0 (:189) | ПОДТВЕРЖДЕНО частично | `uvm_pmm_gpu.c:2400, 2435`; `:183-189` | Root-чанк возвращается в PMA. Но non-pinned память берется пачками по 2^6 чанков (128 MiB), поэтому `nvidia-smi` показывает грубо. Для точного замера `uvm_perf_pma_batch_nonpinned_order=0` |
| 25 | Подходят Turing…Blackwell, не Pascal/Volta (:327) | ПОДТВЕРЖДЕНО | `uvm_hal.c:60+` (таблицы начинаются с Turing; есть и Rubin) | В этом дереве нет ни одного файла Pascal/Volta |
| 26 | Работает на R570/R580 и ядрах 6.17–6.18+ (:115) | НЕ ПРОВЕРЕНО | `conftest.sh:1096-5244` | В 610.57.04 conftest учитывает изменения v6.17, v6.18, v6.19, v7.0 и даже v7.1–7.2. База патча должна совпадать с драйвером на сервере |
| 27 | 64 KiB копируются за 0.5–1.5 мкс (:122) | НЕ ПРОВЕРИТЬ БЕЗ ЖЕЛЕЗА | – | Это без учета прерывания, bottom half, lock, TLB invalidate и реплея. Обещать нельзя до замера |

### Ответы на 11 вопросов

**1. Запись SM в RO.** ПОДТВЕРЖДЕНО: восстановимо. Тип WRITE не фатален (`uvm_gpu_replayable_faults.c:900`). Второй фильтр, `check_fault_access_permissions` (:1262-1330), смотрит на права VMA, а не PTE. «Нет PTE» приходит как INVALID_PTE/INVALID_PDE и обслуживается тем же путем. Read duplication ставит RO через `uvm_va_block_revoke_prot` (`uvm_va_block.c:4952-4993`) и снимает по записи. Переиспользовать можно именно `revoke_prot`, `unmap`, `map`; саму политику нельзя: она живет в масках одного va_block и между процессами не работает.

**2. Структуры.** Маска 512 бит по 4 KiB; у полного блока один чанк 2 MiB. Смешать свои и чужие чанки внутри 2 MiB можно только при принудительных 64K-чанках. Прецедент есть: HMM-блоки форсируют мелкий размер (`uvm_va_block.c:1126-1175`). Цена 64K – потеря 2-MiB PTE и давление на TLB; величина НЕ ПРОВЕРЯЕТСЯ БЕЗ ЖЕЛЕЗА. Turing поддерживает PTE 2M/64K/4K (`uvm_turing_mmu.c:223`), Ampere добавляет 512M, Blackwell – 256G.

**3. Владение.** Самое безопасное – перевести чанк в тип KERNEL на месте. Прецедент: `uvm_pmm_gpu.c:1556-1585` (`nvUvmInterfacePmaPinPages`, затем `chunk->type = KERNEL` под `list_lock`). Обратной операции (Unpin) в интерфейсе нет, поэтому чанк остается невытесняемым до освобождения. Все освобождения сходятся в `uvm_pmm_gpu_free` (:680), там и живет refcount: выход процесса, munmap, unregister GPU (`uvm_va_block.c:8924-8959`) закрываются автоматически. ECC: одна битая общая страница бьет по всем клонам; отдельной обработки в v1 нет.

**4. Точки врезки.** См. (б). `uvm_populate_pageable` managed VMA отклоняет без внутреннего флага (`uvm_populate_pageable.c:111`). SetPreferredLocation, SetAccessedBy, thrashing, access counters и migrate сходятся в `block_populate_pages` и `uvm_va_block_map`. HMM/ATS работают на других блоках, CoW для них запрещен. Записи CE самого UVM идут по физическим адресам и PTE не проверяют, поэтому guard нужен в `block_populate_pages`. Suspend/resume: специальных действий с user-чанками в `uvm_suspend` не увидел, поведение НЕ ПРОВЕРЕНО.

**5. CE.** См. строки 8–9. Для каналов, зарегистрированных в UVM, обслуживание идентично (`uvm_gpu_non_replayable_faults.c:110`). На железе проверить обязательно: `cuMemcpyHtoD`, `cuMemcpyDtoD`, `cuMemsetD8` в RO-страницу.

**6. Ioctl.** См. строки 17–18. Capability-проверок в роутере нет: вызывать может любой, кто открыл `/dev/nvidia-uvm`. Разграничение дает владение fd: параметром передается чужой uvm fd (прецедент `UVM_MM_INITIALIZE`, `uvm.c:59-140`: `fget`, проверка `f_op` и типа fd).

**7. Клон между процессами.** Второй va_space: открыть `/dev/nvidia-uvm`, `UVM_INITIALIZE`, `UVM_REGISTER_GPU`, затем `mmap` с offset = VA. Managed-диапазон создает именно mmap (`uvm.c:858`, `uvm_va_range.c:211`), отдельного ioctl нет. При включенном `va_space_mm` mmap разрешен только процессу-владельцу (`uvm.c:784-787`). Потерянных записей нет: `revoke_prot` ставит RO с TLB invalidate и membar, затем `uvm_tracker_wait`. Более поздняя запись дает fault и ждет `va_block->lock`. Согласованность *между* блоками ядро не дает: источник обязан быть остановлен (`cuCtxSynchronize`).

**8. Блокировки.** См. строку 16.

**9. Ускорители.** Replayable и non-replayable включаются безусловно для всех GPU в таблице (`uvm_gpu_isr.c:382, 409`), то есть Turing и новее. MIG поддержан начиная с Ampere (`uvm_ampere.c:74`), для него нужен реальный RM-клиент. vGPU legacy отклоняется (`uvm_gpu.c:1494`), в SR-IOV heavy чанки мапятся динамически и требуют USER-типа (`uvm_mmu.c:2702`). Для CC физический memcopy внутри VRAM имеет ограничения. v1: отказ при SR-IOV heavy, CC, когерентном Hopper (`uvm_parent_gpu_is_coherent`, `uvm_gpu.h:1840`) и integrated GPU.

**10. Без патча.**

| Вариант | Что дает | Чего не дает |
|---|---|---|
| VMM export + RO-маппинг весов, KV-cache копировать | 0 строк ядра; экономит веса, основную часть VRAM при инференсе | Не прозрачно: запись в RO external-диапазон не обслуживается (`uvm_va_range.h:71-79`). Shim должен знать, что не пишется. Для обучения не годится. Лучший план Б |
| Read duplication | Готово в драйвере | Только внутри одного va_space |
| `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE` | Общий va_space у процессов | Общие и записи тоже, изоляции нет |
| `cuda-checkpoint` | Заморозка и перенос процесса | Общей памяти нет |
| Полная копия внутри VRAM | Просто, CE быстрый | N форков = N объемов |
| Патч из 2 ioctl (рекомендуется) | Прозрачный CoW | См. риски |

**11. Сборка.** README: ядра 4.15+, conftest покрывает изменения до 7.x. Фактически не собирал. Версию userspace сверяет nvidia.ko: строки должны совпасть полностью (`osapi.c:1161-1250`), значит патчить нужно ровно ту версию, что стоит на сервере. `nvidia-uvm.ko` можно подменить отдельно (от него другие модули не зависят), но он берет символы и структуры из nvidia.ko, поэтому собирать оба из одного дерева и тулчейна. `NV_KERNEL_MODULES` задает список модулей (`Makefile:92`). Отладочная сборка с `UVM_ASSERT`: `UVM_BUILD_TYPE=debug` (`nvidia-uvm.Kbuild:5, 25`). При Secure Boot или `CONFIG_MODULE_SIG_FORCE` модуль подписать своим ключом (общее знание о ядре, не из этого дерева). `dkms.conf` в репозитории – шаблон с плейсхолдерами, готового DKMS нет.

---

## (б) Минимальный дизайн

### Идея

«Слой» – это обычный managed-диапазон, который никто не пишет. Держит его демон в своем va_space. Snapshot = клон из sandbox в демон, restore = клон из демона в sandbox. Одна операция вместо FREEZE + CLONE + POPULATE + RELEASE.

Демону CUDA-контекст не нужен: хватает сырого uvm fd. Без MIG `UVM_REGISTER_GPU` не использует hClient (`nv_gpu_ops.c:7796-7820`), а `uvm_va_block_map` без GPU VA space возвращает `NV_OK` (`uvm_va_block.c:8384-8387`). Работоспособность такого «голого» клиента НЕ ПРОВЕРЕНА на железе.

Раз смещения источника и приемника разные (`srcBase`, `dstBase`), один процесс хранит сколько угодно слоев по разным VA. Совпадение VA нужно только у конечного sandbox.

### Структуры

```c
// uvm_gpu_chunk_struct: единственное новое поле, под pmm->list_lock
NvU32 cow_refs;   // число va_block, ссылающихся на чанк; 0 = обычный чанк
```

В `uvm_va_block_t` полей не добавлять. `block_is_cow(block, gpu)`: блок полный, не HMM, `chunks[0] != NULL && chunks[0]->cow_refs > 0`.

Инварианты:
1. `cow_refs > 0` ⇒ тип KERNEL, состояние ALLOCATED, `chunk->va_block == NULL`, запинен в PMA.
2. Ни один PTE не дает записи в чанк с `cow_refs > 0`.
3. UVM не пишет в такой чанк через CE.
4. Все 512 страниц такого блока на момент клонирования resident на GPU.

### Ioctl

```c
#define UVM_COW_CLONE UVM_IOCTL_BASE(1000)      // вызывается на dst fd
typedef struct {
    NvS32           srcUvmFd;                    // IN
    NvU64           srcBase NV_ALIGN_BYTES(8);   // IN, кратно 2 MiB
    NvU64           dstBase NV_ALIGN_BYTES(8);   // IN, кратно 2 MiB
    NvU64           length  NV_ALIGN_BYTES(8);   // IN, кратно 2 MiB
    NvProcessorUuid gpuUuid;                     // IN
    NvU64           sharedBytes NV_ALIGN_BYTES(8); // OUT
    NV_STATUS       rmStatus;                    // OUT
} UVM_COW_CLONE_PARAMS;

#define UVM_COW_QUERY UVM_IOCTL_BASE(1001)
typedef struct {
    NvU64           base   NV_ALIGN_BYTES(8);    // IN
    NvU64           length NV_ALIGN_BYTES(8);    // IN
    NvProcessorUuid gpuUuid;                     // IN
    NvU64           bitmap NV_ALIGN_BYTES(8);    // IN, указатель; бит на 2 MiB: 1 = общий
    NvU64           sharedBytes  NV_ALIGN_BYTES(8); // OUT
    NvU64           privateBytes NV_ALIGN_BYTES(8); // OUT
    NvU64           breakCount   NV_ALIGN_BYTES(8); // OUT, глобальный счетчик
    NV_STATUS       rmStatus;                    // OUT
} UVM_COW_QUERY_PARAMS;
```

Проверки CLONE: `srcUvmFd` – uvm fd типа VA_SPACE; выравнивание и переполнение; диапазоны полностью managed; GPU зарегистрирован в обоих va_space; нет SR-IOV heavy, CC, когерентности, integrated; блоки приемника пустые, иначе `NV_ERR_INVALID_STATE`; диапазоны не пересекаются, если va_space один.

«Грязный с последнего снимка» = бит 0 в QUERY: после снимка все блоки общие, разрыв делает блок приватным.

### CLONE

**Фаза 1, источник.** Память под массив `chunks[length / 2 MiB]` выделить до блокировок. `uvm_va_space_down_read(src)`. По каждому блоку:
1. Блок не создан или нигде не resident – пропустить (NULL).
2. `uvm_mutex_lock(&block->lock)`.
3. Если уже CoW и все страницы на GPU: `cow_refs++`, запомнить чанк, дальше.
4. `UVM_VA_BLOCK_RETRY_LOCKED(block, &retry, uvm_va_block_make_resident(..., gpu, весь регион, ..., UVM_MAKE_RESIDENT_CAUSE_API_MIGRATE))`. После макроса lock удержан, чанк уже распинен (ALLOCATED). Если блок все еще CoW, перейти к п. 3.
5. `uvm_va_block_revoke_prot(..., UVM_PROT_READ_WRITE, &block->tracker)`; маппинги других процессоров снять `uvm_va_block_unmap_mask`. `uvm_tracker_wait(&block->tracker)`.
6. Перевод чанка (новая функция в `uvm_pmm_gpu.c`): под `list_lock` проверить, что чанк не в eviction, `chunk_pin`, `list_del_init(&chunk->list)`; без `list_lock` вызвать `nvUvmInterfacePmaPinPages(pma, &addr, 1, 2M, 0)` (пропустить при `uvm_global_oversubscription=0`: тогда память уже pinned, `uvm_pmm_gpu.c:1950`, и PMA вернет INVALID_STATE); под `list_lock`: `type = KERNEL`, `va_block = NULL`, `cow_refs = 2` (источник + временная), `chunk_unpin(ALLOCATED)`. При eviction или `NV_ERR_IN_USE` откатить, отпустить lock блока, повторить с п. 2.
7. `uvm_mutex_unlock`.

Отпустить va_space источника.

**Фаза 2, приемник.** `uvm_va_space_down_read(dst)`. По каждому ненулевому чанку:
1. `uvm_va_range_block_create`, lock блока, проверить, что пуст.
2. `uvm_va_block_gpu_state_get_alloc`; `chunks[0] = chunk` (временная ссылка переходит блоку); заполнить `resident`, `block_set_resident_processor`, `ever_fully_resident`.
3. `uvm_va_block_map(..., весь регион, NULL, UVM_PROT_READ_ONLY, ...)` в обертке RETRY: page tables могут потребовать повтора.

Дождаться трекера. При ошибке: оставшиеся временные ссылки вернуть через `uvm_pmm_gpu_free`, уже установленные блоки валидны, приемник делает munmap.

Двух блокировок одного уровня нет ни в одной фазе. Клон внутри одного va_space работает тем же кодом.

### Разрыв CoW (`block_cow_break`)

Под `block->lock` и `va_space->lock` (read достаточно), на весь блок:
1. `block_alloc_gpu_chunk(block, retry, gpu, 2M, &new)`. При ошибке вернуть как есть: состояние не менялось.
2. Push: `uvm_push_begin_acquire(..., UVM_CHANNEL_TYPE_GPU_INTERNAL, &block->tracker, &push, "CoW break")`, `ce_hal->memcopy(&push, uvm_gpu_address_copy(new), uvm_gpu_address_copy(old), 2M)`, `uvm_push_end`, `uvm_tracker_add_push_safe(&block->tracker, &push)`.
3. `uvm_va_block_unmap_mask` по всем `block->mapped`. При ошибке освободить `new`.
4. `new->va_block = block; new->va_block_page_index = 0; chunks[0] = new`; `uvm_pmm_gpu_free(&gpu->pmm, old, &block->tracker)` снимает ссылку.
5. `uvm_pmm_gpu_unpin_allocated(new)` сразу, а **не** `block_retry_add_used_chunk`: иначе при сбое последующей копии `block_cleanup_temp_pinned_gpu_chunks` (`uvm_va_block.c:4666`) освободит чанк с живыми данными.
6. `uvm_va_block_map(..., resident-страницы, UVM_PROT_READ_WRITE_ATOMIC, ...)`. Остальное делает штатный путь.

### Врезки

| # | Место | Действие | Закрывает |
|---|---|---|---|
| 1 | Начало `uvm_va_block_service_locked` (`uvm_va_block.c:11968`) | break, если есть `access_type > READ` | Записи SM, CE, CPU |
| 2 | `block_populate_pages` (:2983), ветка GPU, до вычисления `populate_page_mask` | break, если есть non-resident страницы | Любая запись данных в чанк: migrate обратно на GPU, prefetch, policy, zero при discard (:2866-2875) |
| 3 | `uvm_va_block_map` (:8336) | понизить `new_prot` до READ_ONLY | Повышение прав на read fault (`compute_new_permission`, :10682), migrate, accessed_by |
| 4 | `uvm_va_block_discard` (:12237) | вернуть `NV_OK` без действий | Discard – подсказка, содержимое сохранить допустимо |
| 5 | `uvm_va_block_split` (:10499), до `_split_locked` | break | Частичный munmap/mprotect. Отказать нельзя: `uvm_vm_open_failure` уничтожит оба VMA (`uvm.c:381-394`) |
| 6 | `uvm_va_block_write_from_cpu` (:12585) | `NV_ERR_NOT_SUPPORTED` | Запись отладчика по физическому адресу |
| 7 | `uvm_pmm_gpu_free` (`uvm_pmm_gpu.c:680`), после слияния трекера | под `list_lock` `--cow_refs`; не ноль – выйти | munmap, выход процесса, unregister, сбой CLONE |
| 8 | `root_chunk_update_eviction_list` (:1418) | выйти, если чанк не USER | mark_used/unused/discarded |
| 9 | Debug-assert `uvm_gpu_chunk_is_user` (`uvm_va_block.c:1160`) | разрешить `cow_refs > 0` | Отладочная сборка |

Уход страниц с GPU на CPU (чтение CPU, unregister) – это чтение общего чанка, break не нужен. Побочный эффект: ссылка держится, VRAM не освобождается до munmap.

Объем (ОЦЕНКА): 250–400 строк, большая часть рядом со static-функциями в `uvm_va_block.c`.

### Остальные операции без нового кода в ядре

- **READ (hibernate, move):** демон клонирует окно слоя (например, 64 MiB) во временный диапазон, `UVM_MIGRATE` на CPU, пишет файл из своего mmap, munmap. Слой не тронут. Для мелких чтений есть `UVM_TOOLS_READ_PROCESS_MEMORY`, но он идет по 4 KiB с ожиданием (`uvm_tools.c:2390-2560`).
- **POPULATE (wake):** демон пишет данные в свой mmap (`pread`), затем CLONE в sandbox; фаза 1 сама перенесет их на GPU.
- **RELEASE:** munmap в демоне.

---

## (в) Что отрезать в первой версии

ENABLE_COW, FREEZE, PREBREAK_COW, GET_DIRTY, READ/POPULATE/RELEASE_LAYER, STATS как отдельные ioctl; `uvm_cow_layer_t`, цепочки, id, реестр; `cow_shared_mask`, `cow_dirty_mask`, `is_cow_pinned`; 64 KiB; несколько GPU и peer; MIG, vGPU, CC, Grace, integrated; повторное использование чанка при `cow_refs == 1` (v1 всегда копирует).

Когда вернуть 64 KiB: если замер покажет, что форк vLLM переписывает больше 2-MiB блоков, чем помещается в VRAM.

---

## (г) Gate 1

Сборка с `UVM_BUILD_TYPE=debug`, загрузка с `uvm_enable_builtin_tests=1 uvm_perf_pma_batch_nonpinned_order=0`. Доказательство общей памяти – `UVM_TEST_VA_RESIDENCY_INFO` (`uvm_test_ioctl.h:626-673`): физический адрес, тип маппинга, размер страницы.

**Gate 0, до патча (полдня):**
- G0.1 Стоковый модуль 610.57.04 собирается под ядро сервера и грузится вместо штатного.
- G0.2 Диапазон, созданный `mmap(VA, MAP_SHARED|MAP_FIXED_NOREPLACE, uvm_fd, offset=VA)` на fd самой CUDA, принимают `cuLaunchKernel`, `cuMemcpyHtoD`, `cuMemsetD8`. Запасной путь – `cuMemAllocManaged` с одинаковым VA в двух процессах.
- G0.3 Скорость cuBLAS SGEMM и токенов/с на managed против `cuMemAlloc`.
- G0.4 «Голый» uvm fd без CUDA: INITIALIZE, REGISTER_GPU, mmap.

**Позитивные:**
- P1. A пишет шаблон в 1 GiB, CLONE в B. Физические адреса совпадают, маппинг RO, `page_size` 2 MiB, контрольные суммы равны.
- P2. SM-запись 1 байта в B: меняется адрес ровно одного блока; A не изменился; остаток блока совпадает с исходным.
- P3. То же, пишет A (источник).
- P4. SGEMM в B с выходом в клоне: результат бит-в-бит равен запуску без CoW.
- P5. 8 клонов: прирост занятой VRAM равен сумме приватных блоков плюс накладные расходы контекстов.
- P6. Клон клона, 10 уровней; промежуточные закрыть, данные целы.
- P7. A завершается по SIGKILL, B продолжает; после выхода B VRAM возвращается к исходной.
- P8. Цикл READ → файл → POPULATE → CLONE, суммы равны.

**Негативные:**
- N1. Невыровненные base/length, чужой не-uvm fd, непустой приемник, EXTERNAL-диапазон: чистая ошибка, без утечки ссылок.
- N2. `UVM_MIGRATE` GPU→CPU→GPU, запись CPU, `UVM_DISCARD`, частичный munmap в клоне: второй процесс не видит изменений.
- N3. CE-запись в RO-страницу: канал жив, данные верны, в dmesg нет Xid. Решает судьбу PREBREAK.
- N4. VRAM заполнена, запись в клон: ошибка или вытеснение, но не зависание; соседний процесс жив.
- N5. CLONE при работающем ядре в A: паники и порчи нет.
- N6. Гонка: 8 процессов одновременно пишут в один блок, 10^5 повторов.
- N7. Инъекция ошибок (`UVM_TEST_VA_BLOCK_INJECT_ERROR`, `UVM_TEST_EVICT_CHUNK`): без утечек; `uvm_leak_checker=2`.

---

## (д) Пять главных рисков

| # | Риск | Почему | Быстрая проверка |
|---|---|---|---|
| 1 | CUDA не примет нужный VA | `libcuda` закрыта; VMM не подходит (строка 21); внутренние аллокации CUDA не managed и CoW не покрыты | G0.2, час. Не прошло – весь план меняется |
| 2 | OOM при разрыве бьет по всем | Слои не вытесняются, новый чанк 2 MiB взять негде. При ошибке обслуживания UVM отменяет **всю** пачку fault'ов, включая чужие процессы (`uvm_gpu_replayable_faults.c:2949-2957`) | N4. Смягчение: демон держит резерв VRAM и не запускает форк без запаса |
| 3 | 2 MiB слишком крупно | Разреженная запись KV-cache раздувает приватную часть, каждый break копирует 2 MiB | Трасса dirty-блоков vLLM через QUERY; до патча – сравнение хешей по 2 MiB и 64 KiB |
| 4 | Managed медленнее `cuMemAlloc` | Другой путь копирования в CUDA, thrashing и prefetch-эвристики | G0.3. Отключаемо: `uvm_perf_thrashing_enable=0`, `uvm_perf_prefetch_enable=0` |
| 5 | Пропущен путь записи в общий чанк | Тихая порча данных у соседей – худший исход | P1–P8 и N2/N6 на debug-сборке, сверка контрольных сумм слоя после каждого теста |

Дополнительно: ECC-ошибка в общем чанке затрагивает все клоны; падение UVM – это падение хоста для всех арендаторов; версия патча жестко привязана к версии драйвера.
