# 便携解码：`decode-sq` 与库接口

纯 Rust 的解码命令 `decode-sq`、WAV／RF64／CAF 文件输出、APAC CAF／MP4 输入、快速范围解码，以及解码和容器读写库接口。支持的声道布局与 HOA 配置见 [bitstream.md](bitstream.md)。

返回 [README](../README.md)。

## 音频文件输出：`decode-sq INPUT -o FILE`

```sh
mapac decode-sq input.m4a -o output.wav
mapac decode-sq spatial.caf -o output.caf
mapac decode-sq input.m4a -o output.wav --format rf64
mapac decode-sq input.m4a -o window.wav --start-frame 480000 --frames 48000 --access fast
```

Windows PowerShell 使用 `.\mapac.exe`；macOS／Linux 在程序目录使用 `./mapac`。`-o` 是 `--output` 的缩写，与研究目录参数 `--out` 互斥，必须选择其中一个。未提供 `--format` 时，按扩展名（不区分大小写）推断：`.wav`／`.wave` 为 WAV，`.rf64` 为 RF64，`.caf` 为 CAF。`--format wav|rf64|caf` 优先于扩展名；未知扩展名且未显式指定格式时报错。

所有文件均保存交错、小端 **Float32 PCM**，保持采样率与样本精度，不重采样、不下混、不施加 DRC／响度处理。

| 容器 | 布局与写入规则 |
| --- | --- |
| WAV | WAVE_FORMAT_EXTENSIBLE、IEEE Float32、明确的声道 mask 和 `fact`；支持 Mono、Stereo、5.1、7.1、7.1.4 的已确认布局标签 |
| RF64 | 与 WAV 相同的格式和布局；使用 `ds64` 保存 64 位大小与帧数。WAV 的 RIFF 长度无法用 32 位表示时自动升级，也可显式强制使用 |
| CAF | `lpcm`、Float32、小端，保存 `desc`、`chan`、`data`；保留原布局标签、bitmap、描述项及通道顺序，支持 9.1.6、22.2、零至十阶 HOA 和已支持的组合流 |

WAV 按其标准 speaker mask 的位顺序写入。7.1 和 7.1.4 的源顺序 `L R C LFE Ls Rs Rls Rrs ...` 转为 `L R C LFE Rls Rrs Ls Rs ...`，只复制样本位模式。不能准确映射的布局在创建输出前拒绝，并提示 `mapac decode-sq INPUT -o output.caf`；不改成匿名通道。CAF 保留解码器的通道顺序和已有布局描述，HOA 不会被解释为扬声器布局。

文件输出默认不限总大小，使用固定上限的块缓冲，不先生成中间裸 PCM。样本转换和写入在解码线程上完成，写入失败时该次调用直接返回错误。PCM 有效载荷小于 128 KiB 时，解码线程负责计算 `pcm_sha256` 和 `file_sha256`。达到 128 KiB 时，每个摘要各用一个后台线程，按写入顺序计算，每个线程最多排队 4 个数据块。某个线程启动失败时，对应摘要由解码线程计算。`--max-output-mib` 可设置包含头部在内的整文件限额。目标文件必须尚不存在；先在同目录临时文件中写入，完成全部输入核验、帧数校验和 flush／sync 后无覆盖提交，失败清理临时文件。已有文件、目录或符号链接均不覆盖。

目标路径须能表示为有效 Unicode（UTF-8），以便在 JSON 报告中保留完整路径；无法表示的路径在解码音频及创建输出前报错。

仅创建指定的音频文件，JSON 报告写 stdout。文件报告不包含研究模式的 `pcm` 对象，而使用 `output`：实际 `container`、`encoding`、采样率、声道数、有效帧数和起点、`pcm_bytes`／`pcm_sha256`（文件顺序的 PCM 有效载荷）、`file_bytes`／`file_sha256`（含头部的整文件）、`source_layout`、`channel_mask` 和 `source_channel_indices`。后者按输出通道列出其零起始源通道索引。解码设置、环境、输入完整性及访问统计继续记录。

输出 CAF 的音频编码是 LPCM；APAC 容器读取器仍只接受 APAC 音轨。`compare` 继续接受研究目录的 PCM 元数据，不直接读取 WAV／RF64／PCM CAF 文件。

<a id="离散声道快速解码"></a>

## 快速解码

```sh
mapac decode-sq input.caf -o output.wav --fast --threads 4
mapac decode-sq hoa.m4a -o output.caf --fast --access fast --start-frame 48000
```

`--fast` 选择离散声道与单 ASC HOA 的快速数值实现，`--access fast` 选择范围起点之前的扫描方式，两项可以组合。省略 `--fast` 会使用冻结实现。组合流始终使用冻结实现。快速模式把 PCM 零统一写为正零，在同一构建中改变线程数不会改变 PCM 位模式。`--threads 1` 在调用线程执行，`0` 或省略线程数会自动选择最多 8 个工作线程。

快速模式的报告标为 `apac-sq-fast-f32-v2` 和 `approximate_float32`。SQ、CAC 和 HOA 空间恢复使用 Float32，TNS 滤波使用 Float64。离散声道的有效 TNS 滤波器对应的窗口变换使用 Float64。HOA 包存在有效 TNS 滤波器时，恢复后频谱绝对值超过 4096 的输出声道使用 Float64 窗口变换。

单 ASC HOA 快速解码的 `backend` 为 `rust_hoa_sq_drc_off_fast_f32_v2`，`hoa_numeric_profile` 和适用时的 `hoa_recovery_numeric_profile` 为 `apac-hoa-fast-f32-v1`。支持范围、包状态和布局沿用输入的 HOA 配置，显式指定 `--access` 时访问标识仍为 `apac-hoa-access-v1`。

范围报告的 `worker_preparation_sum` 是各工作线程准备已提交包的耗时之和，`ordered_commit` 是主线程顺序提交这些包的耗时，`calling_thread_decode` 记录单线程解码耗时。`packet_decode_and_synthesis` 为这三项之和。比较端到端速度请使用 `total`，并行执行时各包的处理时间会重叠。

Rust 调用方可通过 `Reader::open_with_precision` 和 `Playback::open_with_precision` 选择精度。两者的 `decoder()` 都提供实际的 `ReaderDecoder`，它持有最后提交的元数据和重叠样本。`Reader::read_with` 的回调也能访问它，调用方可在 `Reader::finish()` 后继续解码。`Reader::open`、`Playback::open` 和 `Playback::open_with` 保留原有的 `Decoder` 接口。

`Reader` 和 `Playback` 的 `threads` 指定快速解码的线程数上限。实际线程数还受系统可用并行度和剩余批次数限制，只有一批或只能用一个线程时由调用线程解码。并行解码时，调用线程预读音频包，工作线程提前解码，调用线程按包序提交。排队中、解码中和已准备好但尚未取出的包共用 16 MiB 原始载荷额度。`Reader` 预读前为下一包预留空间。自定义 `PacketSource` 可实现 `max_packet_bytes()` 提供已验证的包长上限，默认按 16 MiB 预留。同一构建内，离散声道的索引和保存的 `.index` 文件可在快速与冻结模式间复用。

直接使用 `FastHoaPlanner` 时，遇到 `HoaPlanOutcome::Sequential` 后，旧 planner 会让后续包也走顺序解码。按包序调用 `finish_prepared` 提交完队列后，从当前解码器重新调用 `hoa_planner()` 即可恢复并行渲染。`Reader` 和 `Playback` 自动处理这一步。

### 解码速度与 Apple AudioToolbox 对比

2026-12-07 在 Apple M4 Pro（8 个性能核、4 个能效核，macOS 27.2.1）上测试提交 `081a04a`，使用 Rust 1.98.0 release 构建，启用 CAC，关闭 BWE2。输入为三条真实的 48 kHz APAC M4A，包含两条 9.1.6（约 2.82 Mbit/s）和一条 22.2（约 4.12 Mbit/s）。

**内存解码。** 每条样本从首包起预读 4,096 包（约 87.4 秒音频）。计时包含解码和交错 Float32 PCM 输出到内存，排除文件读取、写盘和独立的 PCM 比对。多线程列使用 `Reader` 的并行流水线，包含内存包复制、排队和按序提交。Apple `AudioConverter` 由一个线程调用，每次请求 1,024 帧。请求 8,192 帧时耗时变化小于 1.4%。两边关闭 DRC 和响度处理。下表为交错运行的 7 次计时中位数。

| 样本 | Apple | Rust 冻结版 | Rust 快速 1 线程 | Rust 快速 4 线程 | Rust 快速 8 线程 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 9.1.6 A | 337 ms | 1,341 ms | 358 ms | 86 ms | 51 ms |
| 9.1.6 B | 330 ms | 1,324 ms | 336 ms | 79 ms | 49 ms |
| 22.2 | 478 ms | 1,866 ms | 462 ms | 108 ms | 69 ms |

快速单线程的吞吐为 Apple 的 0.94–1.04 倍，4 线程为 3.9–4.4 倍，8 线程为 6.6–6.9 倍。用 `bench_discrete` 另外比较修复前的 `79ee1de`，在这三条真实样本上，修复后的快速单线程内存解码耗时增加约 3–5%，两轮冻结基线波动约 2–3%。在每包都含 12 阶 TNS 的合成立体声压力样本上，快速单线程从 10.8 增至 16.2 µs/包，仍为当前冻结版吞吐的约 1.7 倍，PCM 的 RMS 误差降至修复前的约 1/610。

**导出 30 秒裸 PCM。** 用 `mapac decode --out`（Apple）和 `mapac decode-sq --out`（Rust）从同一批 M4A 的有效音频起点导出 1,440,000 帧。计时为 5 次运行的中位数，包含打开文件、读取、解码和写出 PCM。Rust 会读完整份输入并核验，Apple 范围导出处理所请求的片段。表中的端到端耗时包含各自命令的这些开销。

| 样本 | Apple | Rust 快速 1 线程 | Rust 快速 4 线程 |
| --- | ---: | ---: | ---: |
| 9.1.6 A | 0.391 s | 1.243 s | 1.121 s |
| 9.1.6 B | 0.394 s | 1.080 s | 0.995 s |
| 22.2 | 0.504 s | 1.679 s | 1.523 s |

单独使用 `mapac decode-sq -o output.caf` 导出相同 30 秒时，Rust 的中位耗时如下。22.2 样本约 1.19 秒用于输入读取和完整性校验。每条样本在快速模式下使用 1、4、8 线程时，导出的 PCM 摘要一致。

| 样本 | Rust 冻结版 | Rust 快速 1 线程 | Rust 快速 4 线程 | Rust 快速 8 线程 |
| --- | ---: | ---: | ---: | ---: |
| 9.1.6 A | 1.437 s | 1.085 s | 1.055 s | 1.055 s |
| 9.1.6 B | 1.271 s | 0.910 s | 0.893 s | 0.918 s |
| 22.2 | 1.949 s | 1.453 s | 1.423 s | 1.419 s |

## CAF 容器布局纠错：`--input-layout`

CAF 缺少 `chan` 布局块时，默认已经采用 APAC cookie 的布局；存在但冲突时，默认仍拒绝。确认容器标签有误后，可显式要求：

```sh
mapac decode-sq input.caf -o output.caf --input-layout 9.1.6
mapac decode-sq input.caf --out decoded --input-layout 7.1
mapac decode-sq hoa.caf -o hoa-output.caf --input-layout hoa3
```

可用名称为 `mono`、`stereo`、`5.1`、`7.1`、`7.1.4`、`9.1.6`、`22.2`、`hoa0` 至 `hoa3`；HOA 默认为 ACN/SN3D，`hoa3-n3d` 等后缀表示 ACN/N3D。兼容 `surround51`、`surround71`、`surround714`、`surround916`、`surround222` 别名。

指定布局必须与 cookie 决定的布局等价，不仅比较通道数量。16 通道的三阶 HOA 与 9.1.6、SN3D 与 N3D 不能互相替换。参数只允许修正 CAF 的外部 `chan` 标签／bitmap／描述声明，不修改原文件或 cookie、不重排解码通道、不改变编码元素解释；结构损坏、声道数或采样率冲突仍拒绝。MP4／M4A 直接使用 cookie 布局，包目录也不属于本选项的纠错范围。

显式模式将 `input.layout_source` 记为 `explicit_cookie_layout`，增加 `input.layout_override`：`profile=apac-caf-layout-override-v1`、用户请求与有效布局、原始标签／bitmap／描述项数量及完整 `chan` 载荷 SHA-256、原声明是否匹配 cookie。布局块缺失时原始声明为 null；未启用选项时不增加这些字段。原始标签字节仍参与每次读取的完整性核验，读到一半修改被忽略的标签也会失败。

## 研究目录输出：`decode-sq INPUT --out DIRECTORY`

从自包含包目录或 [bitstream.md](bitstream.md) 所列布局及限定 HOA 的 CAF／MP4／M4A 原文件输出独立 PCM：

```sh
target/debug/mapac decode-sq /path/to/input.caf --out artifacts/demo/caf-pcm
# CAF 范围解码从第 0 包预热；起点越靠后，需要处理的前置包越多
target/debug/mapac decode-sq /path/to/input.caf --out artifacts/demo/caf-window --start-frame 480000 --frames 8192
target/debug/mapac decode-sq artifacts/demo/independent-sq-packets --out artifacts/demo/rust-pcm
# 有效音频坐标，适用于包含已验证前置依赖的包目录
target/debug/mapac decode-sq artifacts/demo/replay-packets --out artifacts/demo/window-pcm --frames 8192
```

一个可重建的独立声道头人工包目录可这样生成（目的目录须不存在）：

```sh
python3 -B - <<'PY'
import sys
from pathlib import Path
sys.path.insert(0, "scripts")
from spectrum_vectors import frame, bundle
path = Path("artifacts/demo/independent-sq-packets")
path.parent.mkdir(parents=True, exist_ok=True)
cases = [{}, {"gain": 200, "left": {0: (1, [1, 0, 0, 0], 200)}}, {}, {}]
bundle(path, [frame(case)[0] for case in cases])
PY
```

当前 `decode-sq` 覆盖 Mono／Stereo／5.1／7.1／7.1.4／9.1.6／22.2 及限定 HOA SQ 配置的包目录、CAF 与受限 MP4／M4A，公共 parameter_b=2，其余资格检查保持明确。双声道旧路径保留原输出；新增声道路径使用相同数学内核和固定 DRC 关闭策略。MP4／M4A 可直接读取下述单音轨封装，不需要预先导出包目录。

输出为比较器可读的 `pcm.f32le`、`pcm.json` 和 `decode-sq.json`。省略范围参数时输出包目录目标窗口或 CAF／MP4 的全部有效音频；`--start-frame` 使用绝对有效音频坐标，`--frames` 指定正的请求长度。包目录的非零导出起点必须有 `replay_window`，并满足独立起点、roll 和 preroll 约束；前置包只建立状态。packet table 的 priming／remainder 只裁剪一次，内嵌帧不增加源时间线，不追加隐含尾帧。短请求结束后仍校验目录未解码部分的完整性，不访问原始音频。

包目录声明了布局时，布局标签须与 cookie 确定的解码布局一致，bitmap 必须为零且不能带声道描述；显示名称不参与比较。布局不匹配会在创建输出目录前报错，避免声道数相同但顺序不同的布局被误标到 PCM。

CAF 输入按文件内容识别，不依赖 `.caf` 扩展名。当前支持 CAF v1、零文件 flags、首块 `desc`、`apac`、可变包长、固定 1024 帧／包及零格式 flags／bits-per-channel。离散布局包含受支持的 1／2／6／8／12／16／24 声道，其中 16 声道为 9.1.6；还支持零至三阶 HOA 及符合条件的组合流，每个 HOA 域最多 16 个系数，组合流总输出最多 255 声道。容器采样率须与 cookie 一致，并属于配置支持的采样率索引 0–12；9.1.6 和部分 HOA 路径另限 44.1／48 kHz，完整条件见[支持边界](support.md)。

要求唯一的 `desc`、`kuki`、`pakt`、`data`；其余块顺序可变，未知块按长度跳过，仅末尾 `data` 允许长度 `-1`。`chan` 缺席时使用从 cookie 解析出的输出布局；存在时，其标签、bitmap 和全部声道描述必须与该布局一致。edit count 可非零；不支持的配置或容器形式返回明确错误，不回退到原生解码。

CAF 默认顺序模式从第 0 包解码，前置 PCM 被丢弃，以建立 overlap、DRC 与内嵌帧状态；不生成未经验证的随机访问依赖信息，也不套用包目录的 4096 包依赖搜索限额。短范围结束后仍读取剩余包作结构与摘要核验，不宣称其 APAC 语法已完成。`pakt` 决定有效帧及 priming／remainder，包长总和须精确覆盖音频数据，空有效区间不增加隐含帧。

`decode-sq.json` 新增 `input`，记录输入类型；CAF 另记录输入规则版本（双声道 `apac-caf-input-v1`，新增布局 `apac-caf-input-v2`）、容器参数、块范围、布局来源、edit count、cookie／音频／包边界摘要和核验状态。音频摘要是顺序拼接的包字节 SHA-256；包边界摘要依次包含每包的索引、数据内偏移、长度、1024 帧数（四个小端 u64）及该包 SHA-256 原始字节。元数据摘要覆盖文件头、所有块头及已使用的块载荷（data 仅 edit count），未知块的载荷不计入。读取前后检查这些摘要、文件长度与修改时间；这是读取一致性检查，不是 CAF 自带校验和或文件真实性证明。容器错误附带 `chunk_type` 与文件 `byte_offset`。历史报告没有 `input` 仍可读取。

CAF 读取器不缓存完整包表或整文件，cookie 上限 8 MiB、单包上限 16 MiB，输出沿用 128 MiB 累计限额。`parse-packets` 继续接受包目录；现有 `inspect`／`dump` 仍为 macOS 原生工具。

验证命令见 [验证范围](validation.md)。

内嵌 preroll 先建立当前帧所需的叠加状态，其 PCM 被丢弃。缺席 CPE 输出已有叠加尾部，然后清空尾部；不能直接将整包当作静音。四种窗口由当前编码类型选择，支持全部相邻组合，不施加未由 APAC 语法要求的 AAC 窗口过渡限制。错误保留输出目录失败标记，拒绝覆盖并沿用累计输出限额。

## MP4／M4A 直接输入

支持非分片、自包含、唯一音轨且唯一 `apac` 样本描述的 ISO BMFF 文件。按内容识别，扩展名不参与判断；保持上述离散布局、限定 HOA、采样率和 SQ 配置限制。

验证命令见 [验证范围](validation.md)。

首版接受 `mp41`／`mp42`／`isom`／`M4A ` 主品牌或兼容品牌，最多 64 个兼容品牌；QuickTime 主品牌暂不支持。`apac` 必须为 version 0、data-reference 1、channelcount=2、samplesize=16 的已核实封装形式，并含唯一完整 `dapa`。这里的 2／16 是容器字段，实际输出声道与布局由 cookie 决定，采样率仍严格核对。其他样本条目版本、`chan`／`wave` 扩展、多描述、外部数据引用、加密、多轨与分片文件明确拒绝。

`stsz` 支持固定／逐包长度；`stsc`、`stco`／`co64`、`stts` 联合确定包位置，chunk 须按样本顺序递增且不重叠，每包 1024 帧。支持 32／64 位 box 长度、前置／后置 `moov`、多个 `mdat`、未引用填充，以及末尾零长度 `mdat`。
媒体 timescale 须等于采样率。含编辑列表时，支持 `elst` v0／v1 的单条编辑，要求媒体起点非负、速率为 1，且编辑时长与电影和轨道时长一致。编辑时长换算到音频帧时必须整除，据此计算起始裁剪、有效帧和末尾填充。

音轨没有 `edts` 时，如果电影和轨道时长精确换算后均等于完整媒体帧数，解码器从第 0 帧输出所有包，不裁剪首尾。报告中 `timeline.source` 为 `full_media`，`edit_duration` 为 `null`。有 `edts` 却缺少 `elst`、多段编辑、空编辑、变速、非整帧换算、`stz2` 和非零 composition offset 仍不支持。

MP4 默认顺序模式也从第 0 包预热，不设 4096 包依赖搜索上限，暂不使用访问依赖表快速定位。`sgpd`／`sbgp` 作为辅助元数据处理，允许 `roll`、`prol` 等分组并存；逐份校验 box 边界并计算摘要，不解释分组的访问语义。短请求仍核验全部输入；完整尾部请求会解码全部外层包。读取器使用有界 box／表游标，不缓存完整 `moov`、包表或文件；沿用 cookie 8 MiB、单包 16 MiB 和累计输出 128 MiB 上限。

样本分组的报告范围 `input.boxes.sgpd`／`sbgp` 保留各类型首次出现的位置，`input.sample_group_box_counts` 记录两类 box 的总数；全部分组载荷均进入元数据摘要。原生验收要求参考报告的每份真实源均包含唯一且已通过的 `head`／`middle`／`refresh`／`tail` 四类窗口，缺失、重复或未通过的窗口会使验收失败。

`decode-sq.json.input` 为 `kind=mp4`、`profile=apac-mp4-input-v1`，包含品牌、轨道、原始样本条目字段、cookie 布局来源、时间线换算、box 范围和一致性状态。音频摘要按样本顺序拼接包字节；包边界摘要依次使用包序号、**文件绝对偏移**、包长、1024 帧数四个小端 u64，后接包 SHA-256 原始字节。元数据摘要按遍历顺序覆盖已读取 box 头及使用的元数据载荷；未知非解码载荷和未引用 `mdat` 填充不计入。开始和结束核对内容摘要、文件长度与修改时间；这是读取一致性检查，并非预存校验和或真实性证明。容器错误使用 `chunk_type` 表示 box 类型，附带文件 `byte_offset`。旧 CAF／包目录报告、数值配置与 PCM 保持兼容。

## 快速范围解码

受支持的离散声道、单 HOA 和 HOA 组合流 CAF／MP4 文件均可显式选择 `--access fast`；默认及原库入口仍使用顺序模式：

验证命令见 [验证范围](validation.md)。

快速模式仍完整读取、核验文件，前缀按码流顺序解析内嵌帧及所有核心，推进空间描述、动态映射、帧内配置、场景图和 DRC 历史。HOA 载波始终完成反量化、CAC／TNS／BWE2、空间恢复、源转换及数值校验，包含最终不输出的组件；扫描省去详细字段／诊断报告和 PCM 合成。离散声道仍沿用原规则：没有有效 TNS／BWE2 运算时使用已证明的有限值界，否则执行相同数值内核。该模式不引入持久索引，不解释 MP4 分组来绕过历史校验，读取成本仍随文件大小增长。

对非空范围，按原始音频坐标从 `max(0, floor(raw_start / 1024) - 1)` 包开始合成；其中 `raw_start` 已包含容器 priming。只丢弃目标前一个外层包的 PCM，即可恢复所有组件的 overlap，之后正常解码。缺席元素、内嵌 preroll、DRC 重述／更新及错误回滚保持原规则。空输出请求仍检查语法、元数据和输入完整性，合成数为零。损坏前缀或数值错误不能被扫描模式跳过；包目录的现有依赖规则不变，`--access fast` 对目录返回错误。

显式访问模式在 `decode-sq.json` 增加 `access`，离散声道规则保留 `apac-sq-access-v1`，HOA 使用 `apac-hoa-access-v1`，区分前缀外层包／内嵌帧、执行数值内核的元素、用有限值界检查的元素、合成起点和外部预热包。`packets`／`raw_frames_decoded` 始终只计实际完整音频解码量；DRC 载荷计数包括已扫描的历史，缺席元素和内嵌音频解码计数仅描述实际合成部分。`metadata_before_output_sha256` 和 `metadata_after_processing_sha256` 可核对状态历史与声明来源；没有输出时前者为 null。扫描不会对外生成虚构频谱。

访问计时分别记录初始化核验（含配置准备）、第二遍读取／收尾核验、前缀扫描、完整包解析与合成、独立合成耗时及总耗时；跨平台摘要排除计时。总计时截至最终解码报告写入之前，性能脚本另测包括进程启动在内的端到端时间，交替模式、丢弃首次热身并比较重复测量中位数。实际收益取决于工具启用情况、目标位置和 I/O。

显式访问模式入口为 `apac_research::decode::decode_sq_with_access(input, destination, SqDecodeOptions { start_frame, frames }, SqAccessMode::Fast, limit)`；`SqDecodeOptions` 和 `SqAccessMode` 均从 `apac_research::decode` 导入，也可使用 `SqAccessMode::Sequential`。省略 CLI 访问选项时，旧报告形状和默认行为不变。数值模型、后端及容器规则标识保持原样，DRC／响度处理关闭和默认 128 MiB 限额仍适用。

## 库接口

使用 `apac_container::CafReader::new_with_layout(source, &layout)` 可显式纠正容器声明，`CafReader::new` 保持严格校验。研究层入口为 `decode_sq_with_input_layout(input, destination, options, access, format, &layout, limit)`：`format=None` 表示研究目录，否则输出对应容器文件；`limit=None` 分别采用目录 128 MiB／文件不限大小。`parse_input_layout` 可将 CLI 使用的布局名称转换为 `ChannelLayout`。

`apac_research::decode::decode_sq_to_file(input, destination, options, access, format, limit)` 提供与 CLI 相同的文件导出。`options` 沿用 `SqDecodeOptions`；`access: Option<SqAccessMode>` 沿用顺序／快速策略；`format` 为 `PcmFormat::{Wav,Rf64,Caf}`；`limit: Option<u64>` 的单位为字节，`None` 表示不限总大小。它返回文件模式的 JSON 报告，旧目录导出入口不变。

已有解码样本的调用方可直接使用 `apac_container::{PcmFormat, PcmSpec, PcmWritePlan, PcmWriter}`：

```rust
let info = decoder.info();
let spec = apac_container::PcmSpec {
    sample_rate: info.sample_rate_hz as u32,
    channels: info.channel_count,
    frames: output_frames,
    layout: info.layout.clone(),
};
let plan = apac_container::PcmWritePlan::new(apac_container::PcmFormat::Caf, spec)?;
// 在创建文件前，可用 plan.file_bytes() 检查空间或配额。
let file = std::fs::OpenOptions::new().write(true).create_new(true).open(output_path)?;
let mut writer = apac_container::PcmWriter::new(file, plan)?;
for samples in decoded_blocks {
    writer.write_samples(&samples)?;
}
let (file, result) = writer.finish()?;
```

计划类型在 I/O 前核验布局与长度，并确定是否使用 RF64。写入器只要求 `Write`，不要求 seek；接收源顺序的完整帧，拒绝非有限值和超额帧数。`finish()` 校验精确帧数和字节数并 flush，返回 sink 与 `PcmWriteResult`（实际计划、PCM 摘要及整文件摘要）。任一写入错误后不能再成功完成。直接使用库写入器时，目标文件的创建、回滚和持久化由调用方负责；CLI 的临时文件提交策略在研究层实现。

使用 CAC 的流需要 `apac-core` 的 `cac` feature（`mapac` 默认开启）；没有它时，`Decoder` 遇到非零 CAC 增益的帧返回 `cac-unavailable` 错误，状态不提交。

活跃 BWE2 需要 `apac-core` 的 `bwe2` feature（`mapac` 默认关闭，需显式外部输入），由可选的 `apac-bwe2` 加载显式外部 LSF 输入并提供谱恢复。不开启时仍解析控制位、索引、增益和复用关系；活跃声道以 `bwe2-unavailable` 拒绝，错误位偏移指向首个活跃声道的控制位。完整解码、快速扫描、HOA transport 和内嵌 preroll 使用同一检查，失败不提交状态。增益索引 0、准确零输入和启用的零频带 SCE 均不会绕过检查；CPE 因零 `max_sfb` 被门控为不活跃时仍可解码。

`apac_core::Decoder` 是单包解码接口：`Decoder::new(&Config)`（或 `from_cookie`）按配置选择立体声、单 ASC 多声道、HOA 或组合流路径，不支持时返回带原因的错误；`info()` 给出采样率、声道数、每包 1024 帧、路径类型和布局；`decode(packet, &mut out)` 把 `1024 × channel_count` 个交错 Float32 样本写入调用方缓冲（不足时报错且不改状态），返回该包的统计 `FrameInfo`；`decode_vec` 返回新分配的样本；`advance(packet)` 只推进状态（快速定位用，之后须先完整解码前一包再导出 PCM）；`checkpoint()` 和 `restore(&checkpoint)` 保存、恢复两包之间的状态（见[播放](#播放media-与-playback)）；`reset()` 回到初始状态。内嵌帧、当前帧、尾部和全部声道合成都成功后才提交状态，失败及重置不会留下半个包的状态。解码路径不记录语法字段；backend、support_scope 等报告标识由 `apac_research::implementation` 根据所选路径给出。文件级入口为 `apac_research::decode::decode_sq` 和 `apac_research::decode::decode_sq_with_options`，后者接受 `(input, destination, SqDecodeOptions { start_frame, frames }, limit)`。这两个文件级入口均接受包目录、CAF 或受限 MP4／M4A 文件。直接使用单包接口时，调用者负责顺序与外部依赖，包目录入口会验证这些条件。

`apac_container::Reader` 把这个循环封装成范围解码接口，`decode-sq` 也走它：

```rust
let source = apac_container::CafReader::new(std::fs::File::open(path)?)?; // 或 Mp4Reader
let mut reader = apac_container::Reader::open(source, Some(start), Some(frames), Access::Fast)?;
let mut pcm = vec![0f32; 1024 * reader.decoder().info().channel_count as usize];
while let n @ 1.. = reader.read(&mut pcm)? { /* pcm[..n × 声道数] 为交错样本 */ }
reader.seek(other_start)?;                         // 双向；终点不变
let (source, decoder, stats) = reader.finish()?;   // 补读剩余包，完成一致性校验
```

- **数据来源**：`PacketSource` 统一 CAF、MP4（`apac-container`）和包目录（`apac-research`）。它提供流描述、帧范围、首包序号、是否允许快速访问，以及按遍读取的包。每一遍都从首包开始，读到末尾时与打开时的首遍核对，并重新扫描结构。
- **打开**：`Reader::open` 的配置检查顺序和拒绝文本与 `decode-sq` 一致。快速访问只用于 CAF/MP4；HOA 和组合流必须包含第 0 包；声道数和布局必须与 cookie 一致。传入已消费过包的来源（包括 `finish` 返回的来源）时，先补完当前遍的完整性校验，再倒回首包建立完整解码历史。
- **读取**：`read` 每次返回下一包中落在范围内的帧数，读完返回 0。`read_with` 另外在输出起点那一包之前回调，供报告记录 `metadata_before_output_sha256`。`Sequential` 从首包起逐包完整解码；`Fast` 对输出前一包之前的前缀只推进状态，从那一包起完整解码。
- **定位**：`seek(frame)` 接受窗口起点到当前范围终点之间的任意帧，结果与在该点新打开的 Reader 逐位相同。
  - 向前跳时，若剩余包的处理方式与新 Reader 完全一致（尚未越过它要完整解码的第一包，且没有读了却未解码的包），就在当前这一遍继续；
  - 否则先补读当前遍剩余的包并完成校验，成功后才倒回首包、重置解码器、重放前缀；新的一遍读到末尾时再次校验。此前已返回 PCM 对应的摘要不会因 seek 丢失，这也意味着回退可能需要读取剩余文件。
- **失败恢复**：包解码失败后，后续 `read` 和 `finish` 会拒绝，必须先成功 `seek`，再从首包重放前缀；失败包不会被定位操作跳过。来源读取、校验或回退失败会使该 Reader 终止使用，后续 `read`、`seek` 和 `finish` 均拒绝。
- **统计**：`stats()` 给出 `decode-sq` 报告所用的计数（前缀扫描、完整解码、预热、缺席元素、内嵌帧、DRC 帧、保存帧）和各阶段耗时。

完整示例见 `crates/apac-container/examples/decode_file.rs`。它按文件头识别 CAF 或 MP4，输出原始小端 Float32 交错 PCM，与同范围的 `decode-sq` 逐字节相同；输出文件必须不存在：

```sh
cargo run -p apac-container --example decode_file -- input.caf output.f32
cargo run -p apac-container --example decode_file -- input.mp4 output.f32 --fast --start 48000 --frames 96000
```

## 播放：`Media` 与 `Playback`

`decode-sq` 和 `Reader` 面向核验：打开时完整读一遍文件，每一遍读到末尾都与首遍核对，往回定位前要补读剩余文件，快速模式也要从第 0 包扫描前缀。播放器需要的是快速打开和有上限的定位代价，`apac-container` 为此另外提供 `Media` 和 `Playback`。它们不改变 `decode-sq` 的行为和输出。

```rust
let media = apac_container::Media::open(std::fs::File::open(path)?)?; // 只读元数据
let mut playback = apac_container::Playback::open(media)?;
playback.extend_index(u64::MAX)?;    // 可选：先建好完整索引，例如在加载线程里
playback.seek(frame)?;               // 有效音频帧，按帧精确
let mut pcm = vec![0f32; 1024 * playback.decoder().info().channel_count as usize];
while let n @ 1.. = playback.read(&mut pcm)? { /* pcm[..n × 声道数] 为交错样本 */ }
```

- **打开**：`Media::open` 按内容识别格式：以 `caff` 开头的是 CAF，其余按 MP4 处理。结构、描述、cookie、声道布局和时间线使用与 `CafReader`／`Mp4Reader` 相同的检查规则和拒绝文本，但只读必要元数据：CAF 读块头、`desc`／`kuki`／`chan` 载荷、`pakt` 的 24 字节表头和 `data` 的 edit count；MP4 读 box 头、流描述、时间线和样本表表头。打开时不计算摘要，不读取整张包表或 sample group 载荷；逐包表项（包括可选的 `ctts`／`stss`）延迟到读包时检查，音频数据也在读包时才读。
- **读包**：`Media::read_packet(&mut cursor, &mut buf)` 按游标读一个包，并检查它在包表和音频数据的边界内。游标走到表末时，检查包表和音频数据是否被恰好用完，拒绝文本与已核验读取器相同。`PacketCursor` 很小且可复制，保存后能从任意位置重读；读取失败时游标不动。这条路径不计算摘要、不重扫结构，因此不核验文件在读取期间是否变化；需要这种保证时使用 `Reader`。
- **输出**：`Playback::read` 输出有效音频（已裁掉 priming 和 remainder），交错 Float32，每次至多 1024 帧。从开头读或在任意 seek 之后读，结果都与相同精度、相同范围的 `decode-sq`、`Reader` 逐位相同。返回 0 前会检查剩余包表及数据边界，包括完全落在 remainder 中的包，拒绝多余表项和样本／时间计数不匹配；这一步只读表项，不读尾包音频、不推进解码器。检查失败可以重试，输出位置保持在结尾。直接 seek 到结尾也执行该检查，耗时取决于尚未检查的表项数量。DRC／响度只读不处理、帧内 trimming 只记录，这两点都与 `decode-sq` 相同。
- **检查点**：`Decoder::checkpoint` 保存两包之间的解析状态，即 DRC 历史以及 HOA 和组件状态，不含 overlap 和配置。`Decoder::restore` 只接受该解码器及其克隆的检查点，恢复后等于一个新解码器 `advance` 到同一位置。`Playback` 每隔 `checkpoint_interval` 包保留一个检查点，默认 64 包（48 kHz 下约 1.4 s）。数量超过 `max_checkpoints`（默认 1024）时，隔一个删一个并把间隔加倍，所以内存有上限；每个检查点通常只有几 KB。
- **定位**：`seek(frame)` 只选起点：当前解码器离目标更近就原地继续，否则恢复目标前一包之前的最后一个检查点。下一次 `read` 先推进到目标前一包，完整解码它以重建 overlap，再输出目标帧。读包和 `extend_index` 经过检查点位置时都会保存检查点。索引覆盖目标后，一次 seek 至多推进 `间隔 − 1` 包、完整解码 2 包；索引尚未覆盖的位置要从最后一个检查点向前推进，代价随距离增长。
- **建索引**：`extend_index(max_packets)` 用解码器的克隆只推进状态，处理至多 `max_packets` 包后返回；走到表末时返回 true，此后 `index_complete()` 也为 true。`indexed_frames()` 给出索引目前覆盖到的位置（检查点被稀疏化后，最后一个检查点可能早于结尾）。它在调用线程里执行：可以在加载线程里调用 `extend_index(u64::MAX)` 再把 `Playback` 交给解码线程（`Playback<File>` 是 `Send`），或者在解码线程空闲时分批调用。
- **并行建索引** `extend_index_parallel(max_packets, threads)` 在本次调用期间最多启动 `threads` 个工作线程。离散声道和单 ASC HOA 流的载波解析（熵解码、反量化、CAC／TNS／BWE2 和数值校验）可由工作线程提前完成。调用线程按包序读包、完成 HOA 空间恢复校验、推进 DRC 历史和场景状态，并保存检查点。检查点、计数、返回值和错误都与 `extend_index` 相同，失败时可能已预读后续包。组合流或可用工作线程不足两个时，由调用线程顺序扫描。所有工作线程在返回前结束。
  - 工作线程和队列共用 16 MiB 的原始包额度。调用线程先从包表取得长度，空间足够才读取载荷。
  - HOA 载波频谱另有 16 MiB 额度。每包为主帧和可能存在的内嵌预卷各预留一帧，每帧按载波数与传输元素数中的较大值计算，每个位置预留 1024 个 `f32`。例如 121 个单声道载波最多允许 16 个包同时在处理或等待按序提交。频谱容量、系统可用并行度和剩余包数都会限制线程数。解析报告、工作缓冲区和检查点另占内存。
- **后台建索引**：边播边建索引用 `Indexer`。`playback.indexer(source)` 以同一输入的第二个句柄（例如再打开一次文件）建一个索引器：它自己打开 `Media`，打开时已知的包表布局（含 MP4 表的位置、大小、条目数、宽度及可选表）、流描述、cookie、时间线、长度或修改时间与播放输入不一致时拒绝。这个检查不读取音频和延迟读取的逐包表项，调用方仍须确保提供同一输入。然后从播放当前最后一个检查点出发，用解码器的克隆只推进状态，在检查点间隔的整数倍处保存检查点。`Indexer<File>` 和 `IndexBatch` 都是 `Send`，可以移到工作线程。`run(max_packets)` 扫描至多 `max_packets` 包，走到表末时返回 true；`take_batch()` 取出至今收集的检查点。由播放器把批次发回解码线程（例如用 `std::sync::mpsc`），在两次 `read`／`seek` 之间调用 `playback.merge_index(batch)`。合并按读包时相同的规则保留应有的检查点，同样稀疏化；收到表末批次后 `index_complete()` 为 true。批次必须按取出顺序全部合并：漏掉一个、导致索引出现缺口时，后续批次以 `index batch does not continue the index` 拒绝；其他播放实例的批次以 `index batch belongs to a different playback` 拒绝；被拒绝的批次不改变索引。索引器遇到失败的包时停在那里，错误带包序号，之前收集的检查点仍可取出合并；重试不会重复保存同一检查点，包括已经取出的检查点。`run_parallel(max_packets, threads)` 与 `run` 的关系，同 `extend_index_parallel` 与 `extend_index`。两个 `*_parallel` 方法只在调用期间创建索引工作线程。运行 `Indexer` 的后台线程和传递批次的通道由播放器管理。

```rust
let mut indexer = playback.indexer(std::fs::File::open(path)?)?;
let (batches, received) = std::sync::mpsc::channel();
std::thread::spawn(move || loop {
    let result = indexer.run(256);
    if batches.send(indexer.take_batch()).is_err() || !matches!(result, Ok(false)) {
        break;
    }
});
// 解码线程，在两次 read 之间：
for batch in received.try_iter() {
    playback.merge_index(batch)?;
}
```
- **保存与加载索引**：立体声、单声道和多声道流的索引可以保存下来，下次打开同一文件时校验后直接加载，不必重新扫描。保存前，在索引器所在的线程上调用 `indexer.input_digest()`：它读取整个输入，算出 SHA-256（`InputDigest`）。对有修改标记的源，复用摘要和保存索引时都会核对打开时的长度与修改标记。对没有修改标记的源，每次取摘要和保存索引都会重算 SHA-256。然后在解码线程调用 `playback.save_index(&digest)` 得到字节。完整和部分索引都能保存，同样的索引总得到同样的字节，写到哪里、何时写由播放器决定。再次打开时，新建索引器调用 `indexer.load_index(&bytes)`，再照常 `take_batch()` 并在解码线程 `merge_index`：加载的批次替换播放的索引（索引已完整时除外），采用保存时的间隔，超过 `max_checkpoints` 时照常稀疏化；加载索引的索引器从最后一个检查点继续。此前启动的索引器如果缺少新间隔所需的检查点，整批会被拒绝，此时可从播放对象新建索引器继续。加载依次检查：整份字节的 SHA-256（`saved index is damaged`）、格式（`saved index uses another format`）、构建标识（`saved index was written by another decoder build`）、长度和包数，以及输入的 SHA-256（`saved index belongs to another input`）；然后检查 cookie 摘要、`cac`／`bwe2` 特性和每个检查点的编码，第一个检查点必须是初始状态。构建标识是解码相关源码、数据表、锁定依赖和目标平台的摘要，所以代码或表一变，旧索引就不再接受，重新扫描即可；BWE2 构建保存的索引不会让无 BWE2 的构建跳过本应返回 `bwe2-unavailable` 的扫描。被拒绝的索引不改变索引器和播放的状态。这些检查防损坏、防过期、防换构建，不防有意伪造：通过全部检查的伪造索引不会破坏内存安全，但 seek 后的输出可能出错，所以索引应放在播放器自己的目录里。加载的开销主要是读一遍文件并计算 SHA-256；`InputDigest::sha256()` 也可以用来给索引文件命名，改名后的同一文件仍能找到它。HOA 和组合流的保存与加载以 `saved indexes cover stereo, mono and multichannel streams only` 拒绝。

```rust
// 索引器所在的线程：
let input = indexer.input_digest()?; // 读一遍文件；保存时也要用
if let Ok(saved) = std::fs::read(&index_path) {
    indexer.load_index(&saved)?; // 不符时返回错误，索引器不变
}
// 解码线程：照常 merge_index(indexer.take_batch())；索引建好或扩展后：
std::fs::write(&index_path, playback.save_index(&input)?)?;
```
- **错误**：解码失败时，播放停在失败的包上：错误带包序号，位置不变，重试会得到相同的错误。这里不跳包、不猜测状态，所以该包之后的位置无法到达，之前的位置仍可 seek。读源错误同样不移动位置，来源恢复后可以重试。

`crates/apac-container/examples/playback.rs` 按播放器的方式解码：先打开，可选地用 `--fast` 启用离散声道或单 ASC HOA 快速解码（配合 `--threads N`，默认 `1` 走调用线程，`0` 自动选线程），可选地建好完整索引（`--index`）或在第二个线程上用 `Indexer` 边解码边建（`--background`），再 seek 并写出原始 Float32，同时打印各阶段耗时。`--index-threads N` 让这两种方式最多用 N 个工作线程扫描离散声道或单 ASC HOA 载波，索引和输出不变。`--index-file PATH` 在 seek 前从 PATH 加载保存的索引（文件存在且与输入和构建相符时），索引建好或扩展后再保存回去，并打印加载、摘要和保存的耗时。索引路径必须与输入和 PCM 输出指向不同的文件。示例在索引的同一目录独占创建临时文件，写好后原子替换索引。HOA 和组合流不保存。不加 `--fast` 时，输出与同范围的 `decode_file` 示例和 `decode-sq` 逐字节相同。

```sh
cargo run --release -p apac-container --example playback -- input.m4a output.f32 --index --start 480000 --frames 8192
cargo run --release -p apac-container --example playback -- input.m4a output.f32 --fast --threads 4 --background
cargo run --release -p apac-container --example playback -- input.m4a output.f32 --index --index-threads 8 --start 480000 --frames 8192
cargo run --release -p apac-container --example playback -- input.m4a output.f32 --index --index-threads 8 --index-file input.index --start 480000 --frames 8192
```

### 播放性能

以下数据来自 2026-10-04 在 Apple M4 Pro（macOS，Rust 1.98.0 release 构建，开启 CAC）上对 142 个真实 APAC 文件（CAF 4 个、MP4／M4A 138 个，共 11.41 小时）的完整播放测试，代码 `c324e88`。每个文件通过 `Media`／`Playback` 从头读到结尾，整曲 PCM 摘要与 `Reader` 顺序解码完全一致，另做了 3,518 次定位检查，全部一致。吞吐为音频时长除以 `Playback::read` 累计耗时（单线程，含读源和解码）：

| 输出 | 文件数 | 加权吞吐（实时倍数） | 最慢文件（倍数） | 首播 p95（ms） | 索引后定位 p95（ms） |
|---|---:|---:|---:|---:|---:|
| 2 ch 立体声 | 1 | 207 | 207 | 1.3 | 3.7 |
| 8 ch（7.1） | 13 | 83 | 80 | 2.3 | 10.1 |
| 12 ch（7.1.4） | 21 | 59 | 55 | 2.2 | 13.6 |
| 16 ch HOA | 2 | 40 | 40 | 2.2 | 20.9 |
| 24 ch（22.2） | 105 | 33 | 23 | 2.9 | 24.3 |

- 全库加权吞吐约 38 倍实时；从打开到首次返回 PCM 中位约 1.9 ms，p95 约 2.9 ms。测试进程的峰值 RSS 不超过约 25 MiB（含参考解码和测试缓冲）。
- 建好索引后，定位加首次读取中位约 3.8 ms，p95 约 23 ms，最大约 57 ms。
- 约 192 万次读块中有 60 次超过该采样率下 1024 帧的时长。因此不要在音频回调里直接解码：在工作线程解码，通过缓冲向回调供数。
- 真实码流的状态扫描仍要完成熵解码、反量化和 TNS／BWE2 等数值运算，只省去合成，所以建索引只比完整解码快约 1.5–2.5 倍。4–11 分钟的曲目完整建索引约需 2–7 s，34.7 分钟的 24 ch 曲目约需 27.5 s；没有索引时首次定位到后段的耗时与之相当（后者约 32 s）。长曲目应在开始播放时就用 `Indexer` 在后台建索引，并在索引覆盖前提示定位较慢。
- 离散声道和单 ASC HOA 流可以用 `extend_index_parallel`／`Indexer::run_parallel` 并行扫描载波（这一项不在上述 M4 Pro 测试内）。下列测试仅覆盖离散声道。在 4 vCPU 云端 Linux 虚拟机（Intel Xeon 2.1 GHz）上，合成的高码率测试流（启用 TNS 和 CAC，每包约 1.4–8 KB）用 4 个线程建索引，24 ch 约为单线程的 3.3–3.9 倍，12 ch 约 2.7–2.9 倍。收益取决于每包可并行的计算量：包只有数十字节的夹具流主要耗在按序完成的部分，12–24 ch 约 1.3–1.6 倍，单声道和立体声没有收益。
- 保存的索引（`save_index`／`load_index`，同样不在上述 M4 Pro 测试内）：加载要读一遍文件算 SHA-256，再走一遍包表，开销随文件大小线性增长，与码流复杂度无关。在同一台虚拟机上，64 s、23 MB 的 24 ch 测试流加载约 25 ms，其中 SHA-256 约 23 ms（约 1 GB/s）；同一条流建索引单线程约 1.6 s，4 线程约 0.49 s。索引文件很小：没有 DRC 声明的流每个检查点约 25 字节；带 DRC 声明的流另存每份不同的声明，夹具流每份约 7.5 KB，共享的字段列表只存一次。

这些数字绑定上述平台、版本和素材，不构成其他平台的运行验收。

`crates/apac-container/examples/realtime.rs` 在任意 CAF／MP4 文件上测量同样的指标：每个文件从头到尾解码 `--repeat` 遍（默认 3；为 0 时只测建索引），可选 `--fast` 和 `--threads N` 测量离散声道或单 ASC HOA 快速流式解码，报告中位倍速、完整建索引的倍速（`--index-threads N` 时最多用 N 个工作线程），以及单次 `Playback::read`（至多一包、1024 帧）耗时的 p50／p99／最大值与 1024 帧时长之比。没有有效音频帧的文件以 `input has no valid audio frames` 报错，继续测量后续文件，最终退出码为 1。没有真实素材时，冻结状态夹具可以加长后写成 CAF／MP4 测试文件（默认每个 3000 包，约 64 s）作为可复现的基线：

```sh
APAC_BENCH_DIR=bench-streams cargo test --release -p apac-container --lib write_benchmark_streams -- --ignored
cargo run --release -p apac-container --example realtime -- bench-streams/*.caf bench-streams/*.m4a
cargo run --release -p apac-container --example realtime -- --repeat 0 --index-threads 8 bench-streams/*.caf
```

夹具包只有数十到数百字节，大多不启用 TNS／BWE2，远小于真实码率，只适合比较同一机器上的版本差异，不能代表真实素材：在一颗 2.8 GHz Xeon 云端 vCPU 上，其解码倍速（22.2 约 38×、7.1.4 约 75×、7.1 约 95–115×）高于上表，建索引倍速（约 70–1100×）更比真实素材高出一个数量级。

## 离散声道状态验收

新增 Mono／5.1／7.1 路径记录 `rust_channel_sq_cac_tns_bwe2_drc_off_f64_fft_v2` 与 `apac-channel-state-v1`，额外统计元素缺席数量。旧双声道后端和状态标识保持不变。报告保留的冻结数值标识为 `apac-sq-math-v2`、`apac-cac-math-v1`、`apac-tns-math-v1` 和 `apac-bwe2-math-v2`，双声道后端为 `rust_sq_cac_tns_bwe2_drc_off_f64_fft_v11`（`apac-sq-math-v2` 起由 v10 升级；v10 对应 `apac-sq-math-v1`）。随 SQ v2 一起，其余后端版本号各加 1（如 `rust_channel_…_v1` → `_v2`、`rust_hoa_salient_…_v1` → `_v2`）；HOA 空间控制的原 `_v2` 已被逐帧控制占用，因此静态控制改为 `_v3`、逐帧控制改为 `_v4`，保证同一后端名不跨数值版本复用。v1 黄金快照保留旧名，状态为 `packet_state_profile=apac-asp-state-v1`。合成仍采用固定顺序的 Float64 IMDCT、正弦窗和叠加，仅最终 PCM 转为 Float32，零统一为正零。报告记录 `numerical_qualification=independent_math_reference`；`complete` 描述导出完整性。报告另记录实际解码／完整性校验包数、预热包、内嵌帧和缺席 CPE 数量，以及常量摘要、编译器和 debug assertions。

验证命令见 [验证范围](validation.md)。

状态参考由人工生成器声明的窗口、频谱与内嵌事件驱动，用 Decimal 直接 IMDCT 求和计算 PCM。验收保留 `atol=1e-6, rtol=1e-5`，跨构建另对所有阶段及 PCM 的小端字节摘要逐位比较。原生诊断区分输入频谱差异、状态／边界证据及完整 PCM 差异；既有 TNS／BWE2 原生压力差异不会被当作新的状态真值。无 DRC 及固定关闭策略的 DRC 编码控制样本完整 PCM 仍按上述容差比较，超差指标与输入保留。`validate_packet_native.py` 和 `validate_drc_native.py` 默认将它单列为兼容性诊断；显式加 `--require-native-pcm` 时，结构通过但 PCM 超差退出 2。独立数学判断仍由便携验证器完成。
