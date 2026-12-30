# Стенд: где за часы взять два сервера с GPU, KVM и своим модулем ядра

Проверено 30 декабря 2026, около 11:00–11:40 UTC. Цены без НДС. Ничего не арендовано и не запущено: все выводы – из документации, публичных API и прайсов. Срок сдачи по заметкам проекта (HACKATHON.md) – 2 января, 22:59 UTC.

Обозначения для KVM: **да** – написано в документации провайдера или это bare metal; **нет** – документация прямо запрещает; **не подтв.** – документа нет, надо проверять на машине.

## 1. Вывод

1. **Основной стенд: GCP, 2 × `g2-standard-16`** (или `-8`), L4 24 GB. Из проверенных это единственный вариант с самостоятельным заказом, где документально подтверждено всё сразу: GPU вместе с вложенным KVM, свои модули, 16–32 Гбит/с, одинаковая платформа CPU, почасовая оплата. $1,15/ч или $0,85/ч за машину.
2. **Главный риск – квота, а не техника.** У новых проектов GPU-квота обычно 0, на бесплатном пробном периоде её поднять нельзя. Заявку надо подать сегодня.
3. **Запасной: OVHcloud Public Cloud, 2 × `l4-90` или `a10-45`**, €0,75–0,76/ч. OVH пишет, что вложенная виртуализация включена, но отдельно про GPU-инстансы не говорит. Проверка на одной машине стоит меньше €1. Сеть 8 Гбит/с, это ниже требования.
4. **Если обе заявки зависнут: AWS `g4dn.metal`** (настоящий bare metal, 8 × T4, $7,82/ч), но там квота тоже 0.
5. **Bare metal с выдачей за минуты** – только Hetzner GEX131-2/-3, но с разовым платежом: у младшей GEX131 он €1 499 за сервер.
6. **Машина для ядра:** Hyperstack RTX A4000, $0,15/ч; Vast.ai VM с RTX A4000, $0,109/ч.
7. **Драйвер: ветка 610 (610.57.04) или 620 (620.85.02). Не 615:** 615.71 не собирается через DKMS на ядре Ubuntu 7.0.0-42.

## 2. Таблица вариантов

### Подходят по документам

| Провайдер, машина | GPU | KVM | Свой модуль | 2 узла в сети | Цена/ч | Выдача | Оплата и допуск | Источник |
|---|---|---|---|---|---|---|---|---|
| **GCP `g2-standard-8`**, 8 vCPU, 32 GB | 1 × L4 24 GB | **да** (G2: Supported) | да, Secure Boot по умолчанию выключен | VPC, до 16 Гбит/с | $0,854; spot $0,511 | минуты после квоты | карта; квота GPU | [1][2][3][4] |
| **GCP `g2-standard-16`**, 16 vCPU, 64 GB | 1 × L4 24 GB | **да** | да | VPC, до 32 Гбит/с | $1,147; spot $0,686 | то же | то же | [1][3][4] |
| GCP `a2-highgpu-1g`, 12 vCPU, 85 GB | 1 × A100 40 GB | **да** | да | VPC, 24 Гбит/с | $3,673; spot $2,204 | то же | то же | [1][3][4] |
| GCP N1 + T4 | T4 16 GB | **да** (N1+GPU: Supported) | да | VPC | цену не снял | то же | то же | [1] |
| AWS `g4dn.metal`, 96 vCPU, 384 GB | 8 × T4 16 GB | **да** (bare metal) | да | VPC, 100 Гбит/с | $7,824 | после квоты | квота G/VT = 0, нужно 96 vCPU на машину, 192 на две | [5][6] |
| AWS `g7.metal`, 192 vCPU | 8 × RTX PRO 4500 | **да** (bare metal) | да | VPC | $28,51 | после квоты | то же; только N. Virginia | [7] |
| Oracle `BM.GPU.A10.4` | 4 × A10 24 GB | **да** (bare metal) | да | VCN | $2 × 4 = $8 | после лимита | лимит GPU, по стороннему обзору, 0 | [8] |
| Oracle, L40S × 4 | 4 × L40S 48 GB | **да** (bare metal) | да | VCN | $3,5 × 4 = $14 | после лимита | то же | [8] |
| Crusoe `l40s-48gb.1x`, 8 vCPU, 147 GB | 1 × L40S 48 GB | **да, с условиями** | вероятно да (полная VM) | VPC, 17,5 Гбит/с | $1,50 | после включения функции поддержкой | карта, не предоплаченная | [9][10] |
| Hetzner GEX131-2/-3, Xeon 5412U | RTX PRO 6000 96 GB | **да** (bare metal) | да | vSwitch, 1 Гбит/с; 10 Гбит/с – плюс 2–3 рабочих дня | база GEX131: €2,40 + €1 499 разово; цену -2/-3 не нашёл, она выше | «usually within a few minutes» | документ или предоплата картой | [11][12][13] |

Условия Crusoe: функцию включает поддержка, гипервизор внутри – только Cloud Hypervisor, QEMU и Hyper-V не поддержаны. У virtax свой VMM, поэтому совместимость под вопросом. Статья поддержки ответила мне 403, текст взят из поискового индекса.

### Подходят по железу, но не в срок или их нет

| Провайдер | Что мешает | Источник |
|---|---|---|
| Hetzner GEX45 (24 GB, €0,343/ч + €209 разово) | поставка с 7-й недели 2027; сеть 1 Гбит/с | [12][13] |
| Hetzner GEX63, GEX131-1 | поставка с 7-й и 6-й недели 2027 | [13] |
| Hetzner GEX44, GEX130 | нет в текущем каталоге и таблице сроков | [12][13] |
| Latitude.sh, H100 `g3.h100.small`, $3,37/ч | `stockLevel: unavailable`; остальные GPU тоже | [14] |
| Vultr bare metal, 8 × L40S $13,37/ч; 4 × A100 $9,59/ч | в API пустой список площадок у всех GPU-планов, облачных L40S тоже | [15] |
| Cherry Servers, сервер от €0,272/ч + A10 $0,474/ч или A40 $0,733/ч | у всех 12 серверов с GPU остаток 0, статус `queue`; сборка до 24 ч. Есть крипта и почасовая оплата | [16] |
| HOSTKEY, RTX 3090, €359/мес | «Buy now», но сеть 1 Гбит/с, обязательный KYC, предоплата; почасовую цену не нашёл. В каталоге есть площадка в России | [17] |
| Leaseweb dedicated L4 | помесячный договор | [18] |
| RunPod bare metal | минимум 8 GPU и 1 месяц | [19] |
| DigitalOcean bare metal GPU | только контракт | [20] |
| Massed Compute, Verda bare metal | по запросу | [21][22] |

### KVM вместе с GPU не подтверждён или запрещён

| Провайдер | KVM | Цена/ч | Источник |
|---|---|---|---|
| **OVH `l4-90`** (22 vCore, 90 GB, L4) | **не подтв. для GPU**; в общем FAQ: «it's enabled (we provide vmx flag)» | €0,75 | [23][24] |
| **OVH `a10-45`** (30 vCore, 42 GB, A10) | то же | €0,76 | [23][24] |
| **OVH `l40s-90`** (15 vCore, 90 GB, L40S) | то же | €1,40 | [23][24] |
| Vast.ai VM | не подтв.: в документации VM ничего нет | 24 GB и больше: от $0,20 | [25] |
| Hyperstack: L40, A6000, RTX PRO 6000 | не подтв. | $1,00 / $0,50 / $2,10 | [26] |
| Scaleway: L4, L40S | не подтв. | €0,75–0,79 / €1,40 | [27] |
| Lambda, Verda VM, TensorDock, Massed Compute VM, Leaseweb Cloud | не подтв. | – | – |
| Fluidstack | данных о самостоятельном почасовом заказе не нашёл | – | – |
| GCP G4 (RTX PRO 6000, AMD Turin) | **нет** | – | [1] |
| AWS G/P обычные (не metal) | **нет**: в списке только M/C/R/X/I 7–8 поколений | – | [28] |
| AWS `g5g.metal` | не подходит: ARM (Graviton) | – | [5] |
| Azure NCasT4_v3, NC A100 v4, NCads H100 v5, NVadsA10 v5 | **нет**: «Nested Virtualization: Not Supported» | – | [29] |

### Замечания

- **GCP менял правила.** В 2023 году документация запрещала вложенную виртуализацию на N1 с GPU, A2 и G2; сейчас запрета нет, а в таблице сравнения серий стоит Supported. Старые статьи с запретом устарели. [1][2]
- **G2 и проброс.** GCP не даёт vIOMMU, поэтому отдать L4 во вложенную VM через VFIO нельзя. Архитектуре, где драйвер и UVM живут на хосте (L1), это не мешает. [2]
- **OVH предупреждает**, что при live migration инстанса ядро может упасть с паникой. Мигрируют ли GPU-инстансы, не написано. [23]
- **NVIDIA V100/V100S у OVH не брать:** это Volta, открытые модули требуют Turing и новее.

## 3. Драйвер, ядро, CUDA

| CUDA | Ветка драйвера |
|---|---|
| 13.0 / 13.1 / 13.2 | R580 / R590 / R595 |
| 13.3 / 13.4 / 13.5 | R610 / R615 / R620 |

Приложения CUDA 13.x работают на драйвере 580 и новее; новые функции 13.5 требуют R620. [30]

**Свежие теги open-gpu-kernel-modules** [31]: 580.196.11 (23.11), 595.112.13 (23.11), 610.57.04 (03.08), 615.78.08 (07.10), 620.85.02 (02.12), 621.73.07 (18.12). Тегов 590 среди последних нет.

**Что ставит apt в Ubuntu 26.04 (resolute-updates)** [32]:

- `nvidia-driver-595-open` – 595.99.02
- `nvidia-driver-610-open` – 610.57.04
- `nvidia-driver-615-open` – 615.71.09
- 620 в архиве не нашёл

**Ядра** [32]: Ubuntu 24.04 HWE уже на 7.0.0-42; `linux-image-gcp` – 7.0.0-1017 и для 26.04, и для 24.04. Требование 6.17+ закрыто на обеих.

**Собирается ли открытый драйвер:**

| Ядро | Что известно |
|---|---|
| 6.17 | NVIDIA указывает 6.17.0-1032 среди проверенных ядер Ubuntu 24.04 для CUDA 13.5 [33] |
| 6.18 | Для 580.95.05 дистрибутивам нужен был патч; в каком релизе исправлено, не установил |
| 7.0 (Ubuntu до -38) | NVIDIA указывает 7.0.0-31 и 7.0.0-38 как проверенные [33] |
| 7.0.0-42 и новее | **615.71.09/.10 не собирается** (`struct cxl_dev_state`). Исправлено в 620.70.06. По словам разработчика NVIDIA, ошибка есть только в 615 и новее, 580 не затронута [34] |
| 7.0.0-1017-gcp | Canonical публикует готовые модули 610-open и 615-open [32] |

Вывод: собирать из тега **610.57.04** (если проект уже опирается на 610) или **620.85.02**. Модуль, прошивка GSP и библиотеки должны быть одной версии. Обновления ядра на время работ заморозить (`apt-mark hold`). Сам я сборку не запускал.

**Не подтверждено:** `nf_conntrack_netlink`, нужный virtax 0.1.27. В пакете `linux-modules-7.0.0-1017-gcp` его нет отдельным файлом (`nf_conntrack` тоже нет, возможно, оба встроены). В `linux-modules-7.0.0-42-generic` файл есть. Проверка: `grep NF_CT_NETLINK /boot/config-$(uname -r)`. Если пусто, поставить `linux-generic`.

## 4. Два worker на одном сервере через VFIO

- **GCP:** невозможно, vIOMMU для вложенных VM не поддержан. [2]
- **Bare metal** (`g4dn.metal`, Oracle, Hetzner): технически возможно, если в BIOS включён IOMMU. Ни у одного провайдера я не нашёл документа, который это обещает.
- Вложенный KVM внутри своей VM требует `kvm_intel nested=1` и `-cpu host`, это обычная настройка своего хоста.
- Известная проблема: у 620.70.06 на GB202 в госте с вложенным VFIO не стартует GSP (issue #1681). [31]
- Лишний слой замедлит KVM и усложнит отладку. Это запас на случай, если дадут квоту на одну машину. Кандидат – один `g4dn.metal`: 8 T4 делятся по 4 на VM, $7,82/ч.

## 5. Машина для разработки модуля (KVM не нужен)

| Вариант | GPU | Цена/ч | 72 ч | Замечание |
|---|---|---|---|---|
| Vast.ai VM | RTX A4000 16 GB | $0,109 | $7,9 | бета, частный хост, предложение на 30.12 [25] |
| Vast.ai VM | RTX 3090 24 GB | $0,201 | $14,5 | Турция, verified [25] |
| **Hyperstack** | RTX A4000 16 GB | $0,15 | $10,8 | ЦОД провайдера, предоплата картой [26] |
| OVH `rtx5000-28` | Quadro RTX 5000 16 GB (Turing) | €0,36 | €25,9 | та же учётка, что у запасного стенда [24] |
| GCP `g2-standard-4` spot | L4 24 GB | $0,423 | $30,5 | та же карта, что на стенде; могут отобрать [3] |

Загрузку своего `nvidia-uvm.ko` ни один из них не обещает; в полной VM с root это должно работать, проверить в первые 10 минут. Обычный режим Vast.ai и RunPod – контейнер, туда модуль не загрузить.

## 6. Бюджет на 3 суток (72 ч без остановки)

| Сценарий | Расчёт | Сумма |
|---|---|---|
| **Основной:** 2 × `g2-standard-16` | 2 × $1,147 × 72 | **$165** |
| То же на `g2-standard-8` | 2 × $0,854 × 72 | $123 |
| То же на `g2-standard-8` spot | 2 × $0,511 × 72 | $74 |
| **Запасной:** 2 × OVH `l4-90` | 2 × €0,75 × 72 | **€108** |
| 2 × OVH `l40s-90` | 2 × €1,40 × 72 | €202 |
| 2 × Crusoe L40S | 2 × $1,50 × 72 | $216 |
| 1 × `g4dn.metal` / 2 × `g4dn.metal` | $7,824 × 72 | $563 / $1 127 |
| 2 × Hetzner GEX131 (база) | 2 × (€1 499 + €2,40 × 72) | €3 344 |
| Машина для ядра, Hyperstack | $0,15 × 72 | $11 |

Диски, IP и исходящий трафик не посчитаны. Разумный лимит: **$250** на основной стенд, машину для ядра и запас. Цены GCP – для Айовы (us-central1), в Европе могут отличаться.

## 7. Риски

| Риск | Что делать |
|---|---|
| Квоту GCP не дадут до праздников. Официального срока для L4 нет; в другом документе Google пишет 2–5 рабочих дней, на форумах есть отказы новым аккаунтам | Подать сегодня: `GPUS_ALL_REGIONS` = 2 и L4 = 2 в 2–3 регионах, отдельно preemptible L4. Лучше аккаунт с историей платежей. Параллельно открыть OVH |
| Квота есть, но нет свободных L4 | Перебрать зоны: G2 есть в europe-west1, -2, -3, -4, -6, central2 и других [35] |
| OVH: `/dev/kvm` на GPU-инстансе не окажется | Час проверки на одной машине до покупки второй |
| OVH: новому проекту не хватит квоты | Ручное повышение через покупку кредита, списывают сразу [36] |
| 8 Гбит/с у OVH | Дельта 15 MiB займёт около 16 мс вместо 13 на 10 GbE; дольше станет полный перенос VRAM |
| Вложенный KVM медленнее | Google называет от 10%; в заметках проекта есть virtax #3051 (первые записи в 2,6–5 раз медленнее с 0.1.26). Цифры для жюри подписывать «nested» |
| Ubuntu обновит ядро, модуль перестанет собираться | `apt-mark hold`, снимок диска после настройки |
| Оплата из Украины | Украины нет в таблице валют GCP, это обычно означает счёт в USD [37]. Прямых запретов для Украины не нашёл, но и подтверждений по каждому провайдеру тоже |
| 32 GB RAM у `g2-standard-8` мало для vLLM и VM | Брать `-16` (64 GB) |

## 8. Что сделать сейчас

1. Человеку: платный биллинг GCP и заявка на квоту; параллельно проект OVH с картой. Регистрацию и оплату агент не выполняет.
2. Создать одну машину и прогнать проверку, вторую – только после успеха.

Команда GCP (не запускалась):

```bash
gcloud compute networks create vx --subnet-mode=auto --mtu=8896
gcloud compute instances create vx-a vx-b --zone=europe-west4-a \
  --machine-type=g2-standard-16 --enable-nested-virtualization \
  --maintenance-policy=TERMINATE --no-shielded-secure-boot \
  --image-family=ubuntu-2604-lts-amd64 --image-project=ubuntu-os-cloud \
  --boot-disk-size=200GB --boot-disk-type=pd-balanced --network=vx
```

Правила firewall для SSH и трафика между узлами добавить отдельно.

Проверка машины:

```bash
uname -r; mokutil --sb-state
grep -cE 'vmx|svm' /proc/cpuinfo; ls -l /dev/kvm
lspci -nnk | grep -A3 -i nvidia
grep NF_CT_NETLINK /boot/config-$(uname -r); sudo modprobe nf_conntrack_netlink
sudo modprobe -r nvidia_uvm && sudo insmod ./nvidia-uvm.ko && dmesg | tail
iperf3 -c <второй узел> -P 4
```

Стенд принят, если `/dev/kvm` открывается, свой `nvidia-uvm.ko` загружен, CUDA-тест проходит, а virtax запускает VM.

## 9. Источники (все открыты 30.12.2026)

1. GCP, сравнение серий, строка Nested virtualization: https://docs.cloud.google.com/compute/docs/machine-resource
2. GCP, ограничения вложенной виртуализации (обновлено 17.12.2026): https://docs.cloud.google.com/compute/docs/instances/nested-virtualization/overview ; версия 2023 года: https://web.archive.org/web/20230601/https://cloud.google.com/compute/docs/instances/nested-virtualization/overview
3. GCP, цены: https://cloud.google.com/products/compute/pricing/accelerator-optimized
4. GCP, G2 и A2, сеть и платформа: https://docs.cloud.google.com/compute/docs/accelerator-optimized-machines ; Secure Boot: https://docs.cloud.google.com/compute/shielded-vm/docs/modifying-shielded-vm
5. AWS `g4dn.metal`: https://instances.vantage.sh/aws/ec2/g4dn.metal ; типы: https://docs.aws.amazon.com/ec2/latest/instancetypes/ac.html
6. AWS, квоты: https://docs.aws.amazon.com/ec2/latest/instancetypes/ec2-instance-quotas.html
7. AWS `g7.metal`: https://instances.vantage.sh/aws/ec2/g7.metal
8. Oracle, API прайса: https://apexapps.oracle.com/pls/apex/cetools/api/v1/products/?currencyCode=USD ; про лимиты (конкурент): https://www.spheron.network/blog/oracle-cloud-oci-gpu-pricing-2026/
9. Crusoe, вложенная виртуализация (403, читал через индекс): https://support.crusoecloud.com/hc/en-us/articles/37184397527835-Nested-Virtualization
10. Crusoe, цены и типы: https://crusoe.ai/cloud/pricing ; https://docs.crusoecloud.com/compute/virtual-machines/overview
11. Hetzner GEX131: https://www.hetzner.com/dedicated-rootserver/gex131/ ; проверка клиента: https://docs.hetzner.com/general/security-and-identify/fraud-prevention-faq/
12. Hetzner, каталог GPU: https://www.hetzner.com/dedicated-rootserver/matrix-gpu/ ; https://docs.hetzner.com/robot/dedicated-server/server-lines/gpu-server/
13. Hetzner, сроки (обновлено 21.12.2026): https://docs.hetzner.com/general/infrastructure-and-availability/order-processing
14. Latitude.sh, данные страницы: https://www.latitude.sh/pricing
15. Vultr, API: https://api.vultr.com/v2/plans-metal ; https://api.vultr.com/v2/plans?type=vcg
16. Cherry Servers: https://www.cherryservers.com/pricing/dedicated-servers ; https://www.cherryservers.com/dedicated-gpu-servers
17. HOSTKEY: https://hostkey.com/gpu-dedicated-servers/dedicated/ ; https://hostkey.com/about-us/compliance-security/
18. Leaseweb (из поиска): https://www.leaseweb.com/en/campaigns/gpu-cloud
19. RunPod (из поиска): https://runpod.io/gpu-bare-metal-server
20. DigitalOcean: https://docs.digitalocean.com/products/bare-metal-gpus/details/pricing/
21. Massed Compute (обзор конкурента): https://www.spheron.network/blog/massed-compute-pricing-2026/
22. Verda: https://verda.com/products
23. OVH FAQ: https://docs.ovhcloud.com/en/guides/public-cloud/cross-functional/faq-pci ; GPU-инстансы: https://docs.ovhcloud.com/en/guides/public-cloud/compute/deploy-a-gpu-instance
24. OVH, цены: https://www.ovhcloud.com/en-ie/public-cloud/prices/
25. Vast.ai: https://docs.vast.ai/guides/instances/virtual-machines ; предложения – публичный API `console.vast.ai/api/v0/bundles`
26. Hyperstack: https://www.hyperstack.cloud/gpu-pricing
27. Scaleway (из поиска, страница цен ответила 403): https://www.scaleway.com/en/l40s-gpu-instance
28. AWS, вложенная виртуализация: https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nested-virtualization.html
29. Azure: https://learn.microsoft.com/en-us/azure/virtual-machines/sizes/gpu-accelerated/ncadsh100v5-series , `nca100v4-series`, `nvadsa10v5-series` там же; NCasT4_v3 (из поиска): https://learn.microsoft.com/azure/virtual-machines/nct4-v3-series
30. CUDA, таблица драйверов: https://docs.nvidia.com/cuda/cuda-toolkit-release-notes/index.html
31. NVIDIA, релизы и issues: https://github.com/NVIDIA/open-gpu-kernel-modules/releases ; https://github.com/NVIDIA/open-gpu-kernel-modules/issues/1681
32. Пакеты Ubuntu: https://packages.ubuntu.com/search?keywords=nvidia-driver-610-open ; https://packages.ubuntu.com/resolute-updates/linux-image-gcp ; https://packages.ubuntu.com/resolute-updates/linux-modules-nvidia-610-open-gcp ; https://packages.ubuntu.com/noble-updates/linux-image-generic-hwe-24.04
33. CUDA, проверенные ядра: https://docs.nvidia.com/cuda/cuda-installation-guide-linux/
34. Сборка 615 на 7.0.0-42: https://github.com/NVIDIA/open-gpu-kernel-modules/issues/1514 ; https://github.com/NVIDIA/open-gpu-kernel-modules/issues/1433
35. GCP, зоны GPU: https://docs.cloud.google.com/compute/docs/gpus/gpu-regions-zones ; квоты: https://docs.cloud.google.com/compute/resource-usage
36. OVH, квоты: https://docs.ovhcloud.com/en/guides/public-cloud/cross-functional/increasing-public-cloud-quota
37. GCP, валюты: https://docs.cloud.google.com/billing/docs/resources/currency
