# Проверка интеграции UVM-Virtax со стоковым virtax v0.1.27

Основа: чтение исходников (тег v0.1.27, commit 8b14ca6) и документации. **Ничего не запускалось**: ни сборка, ни тесты, ни GPU.
Пути даны от корня исходников `virtax@v0.1.27`.
`docs:N` – строка в `docs.virtax.dev/llms-full.txt`.
Вердикты: ПОДТВЕРЖДЕНО (видно в коде или документации), НЕВЕРНО, НЕ ЯСНО (нужен опыт). «Общее знание» – не проверено по исходникам virtax.

**Общий вывод: интеграция на немодифицированном virtax возможна.** Но четыре места спеки надо переписать: сигнал снятия барьера в родителе, обнаружение move, реакция на RST, размещение форков.

---

## (а) Утверждения спеки

### Host-сервис (вопрос 1)

| Утверждение | Вердикт | Где | Правильно так |
|---|---|---|---|
| Схема `name, at, image, command, variables` | ПОДТВЕРЖДЕНО | `cluster/src/configuration.rs:259-276` | Полный список: `name`, `at` (IPv4), `image`, `command`, `args`, `config` (JSON), `variables`. Лишние поля – ошибка. `VIRTAX_NODE` задавать нельзя (`:280-293`) |
| Можно ли путь вместо `image` | НЕВЕРНО | там же | `image` обязателен, локального пути нет. Файлы образа распаковываются в `/var/lib/virtax/services/host/NAME/files` (docs:10874) |
| `GPUD_TOKEN = "<secret>"` | НЕВЕРНО (опасно) | `configuration.rs:259-262`, docs:10989, 11216 | Текстовая переменная видна через `vx host-service get`. Секрет задаётся `{ store = "sto_…", name = "…" }`. Нет секрета – сервис не стартует, повтор до 30 с |
| Пользователь `virtax-uvm-virtax-host` | ПОДТВЕРЖДЕНО | `configuration.rs:1052-1063` | `virtax-<name>`, нижний регистр, до 32 байт |
| Работает «в песочнице, без `/dev/nvidia*`» | НЕВЕРНО | `worker/bin/src/services/host.rs:802-899` | Обычный дочерний процесс worker, а не systemd-юнит. Нет namespace, chroot, seccomp, device policy. Есть смена uid/gid, `setgroups(0)`, `NO_NEW_PRIVS`, `CAP_NET_BIND_SERVICE`, `RLIMIT_MEMLOCK` 8 МиБ (`:940`). `/dev/nvidia*` виден; откроется, если права файла это позволяют |
| Доступ к `127.0.0.1:9401` и unix-сокету | ПОДТВЕРЖДЕНО | там же (сеть и ФС хоста общие) | Для unix-сокета нужны права файла |
| Аргументы `--listen`, `--worker` | ПОДТВЕРЖДЕНО | `host.rs:1307-1316` | В конец добавляются `--listen=<at>` (адрес **без порта**), `--config=<файл>`, `--worker=<сокет>` |
| Рядом можно поставить свой root-демон | ПОДТВЕРЖДЕНО | `installer/node/systemd/virtax-worker.service`, `worker/network/src/network.rs:1863-1890` | Обычный systemd-юнит. Адрес `at` висит на интерфейсе хоста `virtax-net0`, поэтому **root-демон может слушать его сам** |

Перезапуск сервиса: пауза от 1 до 30 с. Переживает рестарт worker (`KillMode=process`, юнит `:21`). Лимитов CPU, RAM и числа файлов в коде запуска не найдено. Смена списка сервисов через `virtax-install up` перезапускает control-узлы и по очереди уводит машины с каждого worker (docs:10925+).

### WhoIs (вопрос 2)

| Утверждение | Вердикт | Где | Правильно так |
|---|---|---|---|
| `virtax.cluster.Hosted/WhoIs(peer_ip)` | ПОДТВЕРЖДЕНО | `cluster/proto/virtax/cluster/hosted.proto`, `services/hosted.rs:61-66` | `WhoIsRequest{address=1}` → `virtax.cluster.Placed`. Нет машины: `NOT_FOUND` с деталью `NoSuchCaller` |
| Возвращает machine id | ПОДТВЕРЖДЕНО, и больше | `cluster/proto/virtax/cluster/cluster.proto:256-288` | `id=1, on=7, phase=8, wanted=9, name=10, labels=11, from=14 (id point), moving=15, arriving=20{from}` |
| Сервис доступен при закрытом egress | ПОДТВЕРЖДЕНО | `worker/ebpf/src/machine.rs:186`, тест `worker/network/tests/programs.rs:1137` | Проверка `is_service` раньше egress-правил, любой порт. IP источника подделать нельзя (`machine.rs:126`) |
| Обходить отсутствие lineage (#3067) только через RAM гостя | НЕПОЛНО | `cluster/src/apply.rs:6678-6680`, `worker/bin/src/work.rs:854-869, 10804` | `Placed.from` стирается при переходе в RUNNING, поэтому после старта lineage действительно нет. Но RUNNING сообщается **после** ответа на хук `after-start-from-point` (или через 10 с). Значит, **внутри хука `WhoIs` отдаёт id point**. Это второй, независимый источник |

WhoIs отвечает только про машины **этого** worker (`worker/bin/src/real.rs:3488-3506`). `NOT_FOUND` значит «уехала, спит, остановлена или удалена»; причину он не говорит.

### Guest-сервис и хуки (вопросы 3 и 4)

| Утверждение | Вердикт | Где | Правильно так |
|---|---|---|---|
| Схема `[[cluster.guest_services]]` | ПОДТВЕРЖДЕНО | `configuration.rs:295-311` | `name, image, command, hooks` обязательны, `keeps` нет |
| Сервис есть в каждой машине | НЕВЕРНО | docs:2370+, 10821+ | Его выдают машине: `vx machine create --service NAME`. Форк наследует. Только `oci` |
| Бюджет хука 5 с | ПОДТВЕРЖДЕНО | `guest/init/src/services.rs:36,429`; `services/hooks.rs:17` | 5 с на сервис, 10 с на всё. Сервисы спрашивают параллельно |
| Сбой хука (молча подразумевается, что безопасен) | НЕВЕРНО | `services.rs:446-468`, docs:11219 | **Ошибка или таймаут не отменяют захват, старт или wake**, только запись в лог. Хук не может наложить вето |
| Родитель не получает хук после захвата | ПОДТВЕРЖДЕНО | `work.rs:12507-12518` и далее | Хука «после захвата» нет |
| `UNQUIESCE` по завершению capture в `Cluster/Events`, 10–50 мс | **НЕВЕРНО** | `control/bin/src/cluster.rs:861-870`, `control/bin/src/machine.rs:465` | `PointCaptured` приходит, когда запрос **принят**, то есть **до** хука. `PointReady` – когда память и диски уже в пуле: без верхней границы. События «машина снова идёт» нет |
| Форк никогда не примет `UNQUIESCE` родителя | НЕ ЯСНО, полагаться нельзя | `work.rs:11702-11717` | vCPU форка идут до хука. Старые TCP-пакеты форка отбрасываются как чужой адрес (`machine.rs:126`), но локальный таймер в нём сработает. Нужна явная проверка machine id |
| Хуки при hibernate | уточнение | `work.rs:12507` (`HeldFor::Point`), `:13058` | **`before-capture` вызывается и при hibernate**, `after-wake` при wake |
| Хуки при move | уточнение | `work.rs:12507`, `:11702` | Прямой move: ни одного хука. Move через пул: `before-capture` нет, но в B придёт `after-wake` (`hooks.rs:21-34`; вывод из кода, не проверен запуском) |
| `/run/uvm-virtax/quiesce.sock` доступен сервису и приложению | ПОДТВЕРЖДЕНО | `guest/init/src/disks.rs:462-505`, `spawn.rs:285-310` | Сервис и приложение делят корень, `/run`, `/tmp`, `/dev/shm`, сеть. У приложения свой PID- и mount-namespace: сервис его процессы видит, но номера PID другие |

**Консистентность (4).** Между ответом хука и паузой vCPU приложение работает. Обычно это один вызов gRPC, но ответ других guest-сервисов может растянуть окно до 10 с (`work.rs:12512-12526`). Запаркованные GPU-вызовы безопасны; остальные потоки пишут RAM, и это нормально. Барьер должен стоять до самой паузы.

Без хука проходят ещё два случая:
- захват **уже приостановленной** машины (`work.rs:12507`, условие `was == Running`);
- захват **спящей** машины: point делается из её гибернации (`apply.rs:4964-4981`). Значит, GPU-снимок гибернации должен годиться и для форка, и удалять его при wake нельзя, пока есть point.

### Hibernate и wake (вопрос 5)

| Утверждение | Вердикт | Где | Правильно так |
|---|---|---|---|
| `machinePhase` → `PHASE_HIBERNATED` | ПОДТВЕРЖДЕНО | `control/bin/src/cluster.rs:783-788` | Событие `MachinePhase{machine, from, to}`, API `virtax.control.machine.Machine/Hibernate` |
| Ждать этого события, чтобы сохранить GPU | НЕВЕРНО | `work.rs:12507, 12986-13160` | Снимать состояние надо **в `before-capture`**: это последний момент до паузы. Отличить от capture: `WhoIs.wanted == PHASE_HIBERNATED`. Событие – сигнал, что VRAM можно освобождать, если выгрузка закончена |
| Освобождать при `PHASE_STOPPED` | НЕВЕРНО без оговорки | `apply.rs:4439-4442` | При move через пул фаза временно STOPPED. Проверять `moving` и `on` |
| Wake на другом worker | ПОДТВЕРЖДЕНО | `control/bin/src/machine.rs:755-764` | Но **выбрать worker в `Wake` нельзя** (`on` всегда пустой). Может попасть на узел без GPU |

Отмена гибернации: машина продолжает на месте, событие `MachineCalledOff{doing: HIBERNATION}`, хука нет (`work.rs:13287`). Барьер снимает тот же счётчик, что и после capture.

### Move (вопрос 6)

| Утверждение | Вердикт | Где | Правильно так |
|---|---|---|---|
| Поле `moving_to` в `Machine/Get` | НЕВЕРНО | `cluster.proto:275` | Поле `Placed.moving`. `Moving to:` – подпись в CLI |
| Старт move виден в `Cluster/Events` | НЕПОЛНО | `cluster.rs:799-805` | Приходит безликое `Changed{MACHINE}`. Лучше поток **`Machine/Moving`** (`control/api/proto/virtax/control/machine.proto:30`): PREPARING, COPYING_MEMORY (round, remaining), SWITCHING_OVER, DONE (held_still), FAILED (why). Ещё проще: опрос локального `WhoIs`, поле `moving` = имя B, API-ключ не нужен |
| RST от B на следующем пакете | ПОДТВЕРЖДЕНО логически | `machine.rs:186` + общее знание о Linux | virtax сам соединение не рвёт и не переносит. **Но если гость молча ждёт ответа в `recv`, пакета нет, и он повиснет.** Нужен heartbeat или короткий keepalive |
| Пауза ~31 мс | ПОДТВЕРЖДЕНО (их стенд) | docs:3869 | p50 31,3, p99 55 мс. Цель 50 мс, потолок 1 с, дальше отмена (docs:9616-9617) |
| Отмена: A держит состояние до подтверждения | ПОДТВЕРЖДЕНО как верный подход | `work/switch.rs:246-460`, `cluster/src/apply/switch.rs:96-132` | В кластере `on=B` меняется **до** запуска на B. До ответа B worker A держит машину приостановленной |
| `vx machine back` возвращает VM в любой момент | НЕВЕРНО | `control/bin/src/machine.rs:790-800` | Только пока есть `arriving`, то есть B ещё не запустил машину. После запуска – обратный `move` |

- До переключения отмена даёт `MachineCalledOff{doing: MOVE}` (`work.rs:14367-14440`). После `back` – `MachineMoved{B→A}` и `MachineCalledOff`.
- Move отклоняется, если машина меняет фазу или уже едет (`apply.rs:4064-4070`). Ожидающий захват выполняется первым (docs:746).
- Нужны минимум два worker и общий пул. Файловый пул установщик отклоняет при двух worker (комментарий в `installer/cluster.example.toml`). x86-64: B должен уметь показать те же CPUID/MSR. arm64: та же модель CPU.

### Point, размещение, гость, образ (вопросы 7–10)

| Утверждение | Вердикт | Где | Правильно так |
|---|---|---|---|
| Удаление point видно | ПОДТВЕРЖДЕНО | `control/bin/src/cluster.rs:884+` | `PointRemoved{point, of}`. Форки продолжают жить (docs:2823), их VRAM-слои удалять нельзя |
| `vx machine create --from-point` | НЕВЕРНО | `cli/src/making.rs:72-74`, docs:310 | `vx machine create "$COPY" --point "$POINT" --service …`, где `$COPY` – копия загрузочного диска point |
| capture «~25 мс» | НЕВЕРНО | docs:3826 | 118 мс до готовности (2 GiB, их сервер) |
| Форки попадут на тот же GPU | **НЕВЕРНО** | `cluster/src/apply/place.rs:1042-1080`, docs:4095-4104 | Без `--on` машина идёт на наименее загруженный worker. Все 8 форков создавать с `--on worker-A` |
| Плагин размещения, labels, constraints | их нет | `plugins/` (только `plugins/try`), docs:4095-4104 | Labels машин не влияют на размещение. Средства: `--on` при создании, `--to` при move, `vx node exclude` для узла без GPU (действует на все машины) |
| Гость: TCP-only | ПОДТВЕРЖДЕНО как правильный выбор | `machine/proto/…/model.proto:324-329` | Пользователь может добавить только block и net. vsock-устройство есть, но на запрос **из гостя** отвечает RST (`worker/vmm/src/vm/virtio/vsock/connections.rs:266-280`, тест `vsock/mod.rs:1469`). virtiofs, DAX, pmem включены в ядре гостя, но устройства дать нельзя |
| UDS, memfd, futex | ПОДТВЕРЖДЕНО | `guest/linux/configs/6.18.66/x86-64.config:1129,1092,263` | Ядро 6.18.66. THP и userfaultfd выключены (`:1063,1095`). `/dev/shm` 50% RAM |
| Скорость гость–хост 92–98% от натива | НЕ ЯСНО | docs:3899-3908 | Цифры гость–host-сервис нет. Есть машина–машина на одном worker: 27,6 Гбит/с. virtio-net с vhost-net, TSO/CSUM есть (`virtio/net.rs:23-36`), MTU 1450. Измерить iperf3 |
| `libcuda.so.1` подменяется | ПОДТВЕРЖДЕНО | docs:10917, `disks.rs:13,500` | Образ становится обычным записываемым диском. Проще всего держать shim в образе guest-сервиса: он виден по `/virtax/services/uvm-virtax-guest/`, дать `--env LD_LIBRARY_PATH=/virtax/services/uvm-virtax-guest/lib`. Старт ждёт файлов сервиса |
| Заголовок фрейма 24 байта | НЕВЕРНО | §4.3 спеки | 4+2+2+8+8+4+4 = **32** |
| `SO_SNDBUF = 16 MiB` | НЕ ЯСНО | общее знание | Обычно режется `wmem_max`/`rmem_max` гостя. Проверить |

Гость: до 64 vCPU (`control/bin/src/machine.rs:542`), предел RAM в коде не найден (НЕ ЯСНО). Guest-сервис стартует параллельно с командой (`guest/init/src/machine.rs:1504-1506`): shim не должен требовать его готовности при `cuInit`.

### Стенд (вопрос 11)

| Утверждение | Вердикт | Где | Правильно так |
|---|---|---|---|
| Ядро 6.17+ | ПОДТВЕРЖДЕНО | docs:3396, 9329 | Модуль `virtax_host` собирает DKMS |
| Пул MinIO/S3 или NVMe-oF | ПОДТВЕРЖДЕНО в части типов | `installer/cluster.example.toml` | `nguid` (NVMe/TCP), `store="s3"`, `store="gcs"`. **NFS как пула нет.** MinIO: НЕ ЯСНО, пул при старте проверяет чтение диапазоном, условную запись (`If-Match`, `If-None-Match`) и условное удаление, иначе отказывает (docs:7474-7486). Проверить |
| Ядро совместимо с драйвером NVIDIA | НЕ ЯСНО | – | Упоминаний NVIDIA/GPU в документации нет. Конфликтов модулей в коде не видно, но сборка открытого драйвера под ядро 6.17/7.0 не проверялась |
| CI на `ubuntu-26.04` с mock-backend | ВЕРОЯТНО | HACKATHON.md §7 | Один worker: чужие зелёные прогоны есть. Два worker: `lab/up.sh` из cleave, по умолчанию virtax **0.1.25**, на 0.1.27 мной не проверен |

---

## (б) Контракт интеграции

### Конфигурация

```toml
[cluster]
raise_after = 0            # только CI: сразу поднять rules

[[cluster.host_services]]  # занимает адрес; трафик слушает gpud (см. «в»)
name  = "uvm-virtax-host"
at    = "10.64.255.200"
image = "ghcr.io/ORG/uvm-virtax-host@sha256:…"   # статический бинарник

[[cluster.guest_services]]
name    = "uvm-virtax-guest"
image   = "ghcr.io/ORG/uvm-virtax-guest@sha256:…"
command = ["/bin/uvm-virtax-guest"]
hooks   = ["before-capture", "after-start-from-point", "after-wake"]

[cluster.worker.storage.target]          # два worker: общий пул
paths = ["IP:4420"]
subsystem = "nqn.…"
[cluster.worker.storage.pools.shared]
nguid = "…"
```

```bash
vx machine create "$BOOT" --on worker-a --service uvm-virtax-guest \
  --env LD_LIBRARY_PATH=/virtax/services/uvm-virtax-guest/lib --net "eth0=$NET" --wait -- CMD
vx machine create "$COPY" --point "$P" --on worker-a --net "eth0=$NET" --wait   # форк
```

### Методы

| Кто | Метод | Зачем |
|---|---|---|
| gpud → сокет worker | `virtax.cluster.Hosted/WhoIs{address}` → `Placed` | авторизация, `wanted`, `moving`, `from` |
| gpud → control :7400 (API-ключ) | `virtax.control.cluster.Cluster/Events{after, follow, machine?, node?}` | конец hibernate, удаление point и машины |
| gpud → control | `virtax.control.machine.Machine/Moving{machine}` → stream | необязательно: точные шаги move |
| init → guest-сервис | `virtax.init.Guest/Configure{config, machine, why}` → `{configured}` | id машины, **новый у форка** |
| init → guest-сервис | `virtax.init.Guest/Hook{moment}` → `{done}` | три хука. id point не передаётся |

Guest-сервис слушает unix-сокет, путь в последнем аргументе: `/run/virtax/services/NAME.sock`.

`Cluster/Events`: журнал в памяти control-узла, 50 000 событий (`control/bin/src/events.rs:13`), теряется при рестарте. События – разность двух состояний, промежуточная фаза может не появиться (вывод из `events.rs` `record`). Поэтому после подключения и обрыва сверяться через `Machine/List` и `Point/List`. RBAC нет: ключ на GPU-узле даёт полные права его создателя.

### Как родитель узнаёт, что пауза прошла

Ведёт сам гость, внешнее событие не нужно. На x86-64 virtax держит в памяти гостя страницу `0xd0000` (`worker/vmm/src/vm/comeback.rs:27-41`):
`magic "virtaxcb"@0, version@8, why@12, sequence@16, time@24, random@32, knows@96, reserved@100, resumes@104, resumed@112`.

| Что было | `sequence` | `resumes` | machine id |
|---|---|---|---|
| родитель после capture; отмена hibernate | без изменений | +1 | тот же |
| прямой move | без изменений | +1 | тот же |
| форк | +1 | – | **новый** |
| wake; move через пул | +1 | – | тот же |

(`vm/mod.rs:1535, 1743, 1815, 2046, 2099`)

Как читать, от простого к запасному:
1. `/dev/kmsg`: модуль гостя пишет `virtax_guest: resumed N: clock set…` (`guest/kernel/c/main.c:86-99`), а для форка и wake строку с `sequence` (`:118-121`). Можно ждать через `poll`.
2. `/dev/mem` по `0xd0000`, нужен root. `STRICT_DEVMEM=y`, но область ниже 1 МиБ не RAM по e820 (`arch/x86_64/boot.rs:101-106`). Тесты virtax так читают соседнюю страницу `0xd1000` (`worker/vmm/tests/comeback.rs:16-17`).

Это внутренний, недокументированный интерфейс: версию закрепить, на старте проверять magic и version.

### Последовательности

**Capture**
1. `Machine/Capture` → событие `PointCaptured{point, of}`. gpud кладёт point в очередь машины.
2. Хук `before-capture` (≤5 с). Сервис запоминает S0, R0, ставит барьер в shim, ждёт выполнения всех отправленных команд, шлёт `PREPARE_CHECKPOINT(session, last_seq)`. gpud: `WhoIs`, `cuCtxSynchronize`, FREEZE, ответ `checkpoint_id`. Shim хранит `checkpoint_id`, `last_seq` и флаг «барьер» в RAM. Ответ `done=true`.
3. Пауза vCPU, снимок, `resume`. Окно до паузы – обычно миллисекунды, максимум ~10 с.
4. Родитель видит `resumes > R0` при `sequence == S0` и снимает барьер.
5. Сбой: хук опоздал – захват всё равно пройдёт. Поэтому сначала барьер и признак «снимок не готов», потом работа. Форк с этим признаком получает явную ошибку CUDA, а не чужие данные. Захват сорвался после хука – virtax повторит его и снова позовёт хук: операция должна быть идемпотентной. Пауза не наступила за 15 с – снять барьер и **пометить снимок недействительным на хосте**.

**Fork**
1. Машина создана с `--on` и точкой. vCPU идут, барьер унаследован. Старый TCP мёртв молча, без RST: закрыть и открыть заново.
2. `Configure(новый machine id)`, затем хук `after-start-from-point`, вместе ≤5 с.
3. `RESTORE_FORK(checkpoint_id, last_seq)`. gpud сверяет: id из `WhoIs` не равен владельцу; `WhoIs.from` = point этого снимка; `last_seq` совпал. Иначе отказ.
4. CLONE, новый `session_id`, снять барьер.
5. Не успели за 5 с – машина всё равно станет RUNNING. Барьер держать, продолжать попытки в фоне. `WhoIs.from` к тому времени может исчезнуть.

**Hibernate**
1. `wanted = HIBERNATED`, хук `before-capture`. gpud видит `WhoIs.wanted == HIBERNATED`: FREEZE и запуск выгрузки.
2. virtax сохраняет память в пул (предел 600 с, `work.rs:38`), затем `MachinePhase → HIBERNATED`. Машина ни на каком worker.
3. gpud завершает исполнитель, когда есть **и** событие, **и** подтверждённая выгрузка. virtax выгрузку VRAM не ждёт.
4. Отмена: `MachineCalledOff{HIBERNATION}`, гость сам видит `resumes+1` и продолжает со старой сессией.

**Wake**
1. Worker выбирает кластер. Хук `after-wake` ≤5 с, id прежний.
2. `RESTORE_WAKE(checkpoint_id, last_seq)`: если выгрузка не готова, взять слои у прежнего worker, иначе из хранилища. VRAM в десятки GiB за 5 с не загрузить: держать барьер, хук не обязан дождаться.
3. Узел без GPU: понятная ошибка и `vx machine move --to GPU-узел`.

**Move (прямой)**
1. gpud A замечает `WhoIs.moving = B` (опрос ~100–200 мс для активных сессий) и начинает pre-copy на gpud B.
2. virtax: до 30 раундов, до 600 с (`work/straight.rs:20,33`), затем пауза, `on = B`, запуск на B. Хуков нет.
3. Гость: `resumes+1` или RST. Shim закрывает соединение, подключается к тому же адресу (теперь B), `HANDOVER_RESUME(session, last_acked_seq)`.
4. gpud B: `WhoIs` подтверждает машину, запрашивает у A финальную дельту и `last_executed_seq`, применяет, подтверждает. Только теперь A освобождает VRAM.
5. A **отказывает в новых командах**, как только начал финальную передачу. Повтор выполненных команд отсекает `seq`.
6. Отмена до переключения: машина на A, соединение **живо**, но `resumes` мог вырасти. Рост `resumes` – повод проверить связь, а не признак переезда.
7. A недоступен после переключения: дельта потеряна. Честный исход – потеря сессии CUDA (`CUDA_ERROR_DEVICE_UNAVAILABLE`), а не продолжение с дырой.

**Move через пул** (`move_way="pool"` или запасной путь, `work/switch.rs:28-45`): фаза на миг STOPPED, `sequence+1`, machine id прежний, хук `after-wake` без `before-capture`. По `after-wake` без барьера выполнять тот же `HANDOVER_RESUME`, а не восстановление из снимка.

**Back**: пока B не запустил машину. `MachineMoved{B→A}` + `MachineCalledOff{MOVE}`. gpud A продолжает сессию, B удаляет предзагруженное.

**Удаление**
- `PointRemoved{point}`: снять ссылку point на снимок. Слои живут, пока их держат форки.
- `MachineRemoved` или `MachinePhase → STOPPED` при пустом `moving`: завершить исполнитель.
- `WhoIs = NOT_FOUND`: ничего не удалять, сначала выяснить причину через `Machine/Get`.

### Таймауты

| Что | Значение | Где |
|---|---|---|
| Хук сервиса / все хуки | 5 с / 10 с | `services.rs:36`, `hooks.rs:17` |
| Заморозка дисков | 30 с | `work.rs:33` |
| Сохранение гибернации в пул | 600 с | `work.rs:38` |
| Пауза move: цель / потолок | 50 мс / 1 с | docs:9616-9617 |
| Ожидание, что B запустил машину | 120 с | `work.rs:155` |
| Узел признан мёртвым | 30 с | `cluster.example.toml` (`dead_after`) |

---

## (в) Упрощения

1. **Убрать прокси.** gpud сам слушает `10.64.255.200:9400` и сам зовёт `WhoIs` через `/var/lib/virtax/services/host/uvm-virtax-host/hosted/worker.sock`. Образ host-сервиса – заглушка, которая не занимает порт. Исчезают лишнее копирование и `GPUD_TOKEN`. Проверить порядок запуска: адрес и сокет появляются после старта worker, gpud должен повторять bind.
2. **Убрать `UNQUIESCE` и зависимость от событий в горячем пути.** Барьер снимает сам гость по `resumes`.
3. **Обнаруживать move локальным `WhoIs`**, без API-ключа. Ключ нужен лишь для уборки (point, машины).
4. **Различать capture и hibernate** по `WhoIs.wanted`, один хук и один код.
5. **Сверять lineage дважды:** `checkpoint_id` из RAM и `WhoIs.from` в хуке.
6. **Shim раздаёт guest-сервис**, образ приложения не меняется.
7. **Первая версия без pre-copy VRAM:** остановка, перенос, продолжение. Корректность та же, пауза длиннее. Pre-copy – после зелёных тестов.
8. **Контроллер размещения не писать:** `--on`/`--to` и `vx node exclude` для узлов без GPU.

---

## (г) Риски и проверки

| # | Риск | Проверка |
|---|---|---|
| 1 | Сигнал `resumes` – внутренний интерфейс | В CI: capture ×100, строка `resumed` приходит каждый раз, барьер снят < 100 мс |
| 2 | Окно «хук ответил – пауза» | Приложение непрерывно шлёт команды во время 100 захватов; форк сверяет `last_seq` и контрольную сумму |
| 3 | Гость висит в `recv` после move | Move при простаивающем `cuStreamSynchronize`; без heartbeat тест должен падать |
| 4 | `WhoIs.from` внутри хука (вывод из кода) | Лог `WhoIs` в хуке для 20 форков |
| 5 | Форк или wake на узле без GPU | Кластер GPU + без GPU: понятная ошибка |
| 6 | Захват приостановленной и спящей машины | Оба случая: корректно или явный отказ |
| 7 | Хук дольше 5 с | Искусственная задержка 6 и 12 с: форк отказывается, порчи нет |
| 8 | A умирает во время финальной дельты | `kill -9` gpud A: ошибка CUDA, не тихая порча |
| 9 | Move через пул | `move_way = "pool"`: путь `after-wake` без барьера |
| 10 | Драйвер NVIDIA + ядро 6.17+/7.0 + `virtax_host` | Первым делом на GPU-сервере: сборка, `nvidia-smi`, `cuBLAS`, запуск VM |
| 11 | Скорость TCP гость–хост | iperf3 с адресом host-сервиса, 1 и 8 потоков; RTT p50/p99 |
| 12 | Вложенный AMD виснет после move (#3109, из HACKATHON.md) | Для move брать bare metal или Intel |
| 13 | 4 vCPU/16 GB в CI на два worker | Проверить `lab/up.sh` на 0.1.27 до обещаний в ТЗ |

### Два worker на одном раннере (cleave `lab/up.sh`, прочитан, не запускался)

- Хост – control и worker-0. Привилегированный контейнер с systemd – worker-1, второй – ingress.
- worker-1 получает **свою копию модуля**: исходник DKMS с именем `virtax_host1` и устройствами `virtax1-*`.
- Пул общий: файл через `losetup`, раздаётся `nvmet-tcp` с хоста.
- Нужны `THROWAWAY=yes LAB_WORKERS=2`; версия задаётся `VIRTAX_VERSION`. Скрипт удаляет каталоги раннера, на рабочей машине не запускать.
- Лицензию репозитория перед копированием проверить.

В CI без GPU проверяются с mock-исполнителем: хуки, барьер, WhoIs, fork, hibernate/wake, move, отмена, уборка, `seq`. Не проверяются: UVM-патч, CUDA, VRAM, скорость.

### Чего я не выяснил

- Предел RAM машины.
- Подходит ли MinIO как пул virtax (нужно условное удаление по `If-Match`).
- Точное поведение хука при move через пул (вывод из кода).
- Права на `/dev/nvidia*` у пользователя host-сервиса (зависит от установки драйвера).
- Влияние простоя vCPU на соединение с host-сервисом при паузе дольше секунды.
