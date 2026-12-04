# Структура библиотек FVid

Статус: актуальная структура workspace и направления дальнейшей декомпозиции, декабрь 2026. Документ фиксирует реальные границы пакетов, фич и `unsafe`-кода в репозитории.

## Текущие пакеты workspace

В корневом пакете `fvid` находятся публичный библиотечный фасад, `playback`-рантайм (`src/playback/{audio,video,subtitles,runtime}/`), интерактивный плеер (`src/player/`, `fvid-player`), GPU-шейдеры (`wgpu`/`naga`), MCP-сервер (`src/mcp/`) и CLI (`fvid`). На уровне `[workspace.lints.rust]` действует `unsafe_code = "forbid"`.

Специализированные пакеты в `crates/`:

| Crate | Назначение | Политика `unsafe` |
|---|---|---|
| `fvid-media` | Собственные (без FFmpeg/libav) медиаоперации: контейнеры (MP4, Matroska/WebM, AVI, Ogg, WAV/AIFF/AU/CAF, ADTS/MP3, HLS, HTTP), видео- и аудиофильтры, расчёт громкости и `loudnorm`, рендеринг субтитров, планы и экспорт | `#![deny(unsafe_code)]`, `#![deny(unsafe_op_in_unsafe_fn)]`; локальный `#[allow(unsafe_code)]` разрешён только в модулях системного бюджета/errno и опциональных `native-cuda` FFI-обёртках |
| `fvid-codecs` | Безопасные декодеры и кодеры видео и аудио (AVC/H.264, HEVC/H.265, VP8, VP9, AV1, FFV1, ProRes, MJPEG, MPEG-1/2/4, VC-1, DNxHD, FLAC, ALAC, Vorbis, AC-3/E-AC-3, DTS, MP1/MP2/MP3, G.711/G.722/G.726, ADPCM, GSM, WavPack и др.) | `forbid(unsafe_code)` (workspace) |
| `fvid-opus` | Собственный декодер Opus (SILK + CELT, RFC 6716 / RFC 8251) | `forbid(unsafe_code)` (workspace) |
| `fvid-control` | Кооперативная отмена (`CancelFlag`), лимиты бюджета (`CopyOptions`) и прогресс (`ProgressHook`) | `forbid(unsafe_code)` (workspace) |
| `fvid-media-info` | Общие структуры метаданных probe, планов и статистики без зависимостей на I/O или кодеки | `forbid(unsafe_code)` (workspace) |
| `fvid-cpu` | Изолированные SIMD-ядра (AVX2, SSE4.1, NEON), упаковка планарного PCM и ограниченный пул потоков (`parallel`) с panic-safe join | `#![allow(unsafe_code)]`, `#![deny(unsafe_op_in_unsafe_fn)]` |
| `fvid-platform` | Низкоуровневые сервисы ОС: оценка доступной физической памяти (`host_statistics64` / `/proc/meminfo` / `GlobalMemoryStatusEx`), атомарный `rename_noreplace` и приоритет потоков воспроизведения | `#![allow(unsafe_code)]`, `#![deny(unsafe_op_in_unsafe_fn)]` |
| `fvid-vt` | Аппаратное декодирование и кодирование H.264/HEVC через VideoToolbox + Metal на macOS с защитой колбэков `catch_unwind` | `#![allow(unsafe_code)]`, `#![deny(unsafe_op_in_unsafe_fn)]` |
| `fvid-cuda` | Динамическая загрузка CUDA Driver API, NVRTC и NVDEC/NVENC без линковки с `libav*` | `#![allow(unsafe_code)]`, `#![deny(unsafe_op_in_unsafe_fn)]` |
| `fvid-camera-ffi` | Отдельный `staticlib`-пакет (`workspace.exclude`) с C ABI для macOS CameraHost / CoreMediaIO CameraExtension; все `extern "C"` точки входа защищены проверками указателей и `catch_unwind` | `#![allow(unsafe_code)]`, `#![deny(unsafe_op_in_unsafe_fn)]` |

Ключевые Cargo-фичи корневого пакета `fvid`:
- `default = ["gpu", "cuda"]` — базовые фильтры Y4M/GPU и динамический адаптер CUDA;
- `media` — собственные файловые и сетевые (`http-input`) медиаоперации `fvid-media`;
- `player` — интерактивный плеер, аудиовывод CPAL с lock-free SPSC кольцевым буфером на RT-нити, субтитры и аппаратный VideoToolbox на macOS;
- `mcp` — сервер Model Context Protocol (stdio и HTTP с проверкой Bearer-токена в постоянное время и относительными путями в пределах рабочей директории);
- `videotoolbox`, `media-cuda`, `airbug` — опциональные аппаратные и телеметрические интеграции.

## Предлагаемая структура модулей

Сначала привести в порядок границы внутри существующего crate и только затем извлекать стабильные Cargo crates:

```text
src/
  lib.rs                 # публичный фасад и совместимые re-export'ы
  error.rs               # типы ошибок и контекст диагностики
  media/                 # общие типы времени, stream/frame/audio, цвет и buffer views
  y4m/                   # Y4M reader/writer, проверки геометрии, трансформации
  graph/                 # описание операций и проверка графа (когда появится реальный граф)
  planner/               # выбор форматов/backend и объяснение конверсий (после вертикального среза)
  runtime/               # offline/preview/live scheduling, backpressure, cancel и flush
  format/                # контейнеры; модуль на формат, без логики UI
  edit/                  # намерение редактирования и выбор execution plan
    trim.rs              # временные диапазоны
    concat.rs            # модель склейки
    transform.rs         # crop / flip
    plan.rs              # выбор packet-copy или transcode
    planner.rs           # гибридный план по дорожкам
    project.rs           # описание проекта редактирования
    stream_policy.rs     # copy / transcode / drop для дорожек
  codec/
    video/               # avc, hevc, vp9, av1
    audio/               # pcm, aac, ac3, flac, ...
  filter/                # color, geometry, audio filters
  backend/               # контракты выбора backend и общие адаптеры
  playback/              # открытие источников, декодирование и playback policies
  app/                   # CLI/MCP/UI как входные адаптеры
crates/
  fvid-cpu/              # SIMD/unsafe kernels и scoped parallel pool
  fvid-cuda/             # CUDA Driver API / NVRTC / NVDEC / NVENC adapter
  fvid-vt/               # VideoToolbox / Metal FFI
  fvid-platform/         # OS-specific services (память, атомарный rename, приоритеты нитей)
  fvid-control/          # CancelFlag, CopyOptions, ProgressHook
  fvid-media-info/       # общие структуры probe/plan/stats
  fvid-codecs/           # безопасные видео- и аудиокодеки
  fvid-opus/             # безопасный декодер Opus
  fvid-media/            # собственные контейнеры, фильтры, громкость и экспорт без libav
  fvid-camera-ffi/       # изолированный C ABI мост для macOS CameraExtension
```

`graph/`, `planner/`, `runtime/` — будущие модули, не повод заранее вводить абстракции без потребителей. Сейчас не нужно ни выносить каждый codec в crate, ни создавать общий plugin ABI.

## Будущие границы crates

Когда зависимости и циклы можно будет выразить тестами, разумна такая последовательность:

| Crate | Владеет | Не зависит от |
|---|---|---|
| `fvid-core` | типы media/time, error, capabilities/ports, leases и бюджеты | UI, CLI, конкретный codec/container, wgpu, Tokio, libav |
| `fvid-formats` | demux/mux конкретных контейнеров и их metadata mapping | player UI, hardware backend |
| `fvid-codecs` | собственные codec implementations, codec-specific state | контейнеры и UI |
| `fvid-processing` | CPU filters и позднее graph/planning APIs | файловая система, UI |
| `fvid-runtime` | исполнение выбранного плана, очереди, cancel/flush/backpressure | конкретные контейнерные форматы и окна |
| `fvid-backend-*` | CPU/GPU/platform adapters и device interop | детали пользовательского интерфейса |
| `fvid` / бинарь | удобная сборка API, features, CLI; отдельное приложение player при необходимости | внутренние детали других слоёв сверх их публичных API |

Ports/capabilities определяются со стороны потребителя. Например, runtime просит узкий `PacketSource`/`FrameDecoder`, а не передаёт огромный `MediaBackend` со всеми функциями. `fvid-formats` и `fvid-codecs` работают с общими типами `fvid-core`; container не декодирует кадр, а codec не открывает окно.

Практический критерий извлечения crate: он имеет одного владельца ответственности, полезную самостоятельную сборку/тесты и действительно более узкие зависимости. Если выделение добавляет циклические path-dependencies или только перемещает файлы, оставляем модулем.

## SOLID и DRY: правила для этого репозитория

- **S — Single Responsibility.** Не помещать парсинг контейнера, codec decode, playback policy и рендер окна в один тип. Разделять сначала по изменяющейся причине: формат, codec, устройство, режим выполнения.
- **O — Open/Closed.** Новый codec/container/backend добавляется отдельным модулем и capability-реализацией; не раздуваем один центральный `match` во всех слоях. Где dispatch обязан быть явным, держим его в одном registry/entrypoint.
- **L — Liskov Substitution.** Интерфейсы описывают реальные обещания: drain/flush, timestamps, format-change, cancellation и ownership. Не объявлять backend взаимозаменяемыми, если один теряет кадры, не поддерживает формат или имеет другие гарантии памяти.
- **I — Interface Segregation.** Раздельные узкие контракты для demux, decoder, filter, encoder, mux, device transfer и telemetry. Не вводить монолитный trait, который вынуждает простой CPU filter реализовывать работу с файлами и GPU.
- **D — Dependency Inversion.** Внутреннее ядро зависит от доменных типов/контрактов; platform, GPU, libav, UI и CLI — внешние адаптеры. Feature flags управляют сборкой адаптеров, но не должны менять семантику core API.
- **DRY без преждевременной унификации.** Общими делать проверяемые механизмы (checked allocation, rational/timebase, buffer lease, диагностический контекст) только при совпадающей семантике. Не сводить codec-specific state machines или различающиеся container правила к универсальной «магической» абстракции. Не создавать общий `utils.rs` как бесхозную свалку.

## Порядок изменений

1. **Сделано частично.** Корневой фасад `fvid` сохранён; добавлены `fvid::y4m`, `fvid::edit` и сгруппированные `fvid::playback::{video,audio,subtitle_tracks,runtime}`. `fvid::edit` пока содержит только модель операций и объяснимый выбор между packet-copy и decode/process/encode; выполнение будет подключено после стабилизации format/runtime контрактов. Старые module paths остаются рабочими. Следующее — так же упорядочить `format` API и сократить случайную публичность implementation modules.
2. **Сделана физическая группировка.** Playback reader-файлы разложены в `playback/{video,audio,subtitles,runtime}/`; legacy root declarations указывают на эти пути. Внутри групп API пока реэкспортирует root-модули для совместимости; дальнейшее сужение visibility требует отдельного migration plan.
3. Разделить верхние уровни API/CLI: библиотечные команды и файловая публикация — в application/binary слое, не в codec или core.
4. Поддерживать строгую границу `unsafe`: все чистые парсеры, демультиплексоры, мультиплексоры и фильтры в `fvid-media` остаются под `#![deny(unsafe_code)]`, а платформенные вызовы и SIMD изолируются в `fvid-cpu`, `fvid-platform`, `fvid-vt`, `fvid-cuda` и `fvid-camera-ffi`.
5. Извлечь `fvid-core` тогда, когда появится второй независимый consumer или адаптер и контракт типов стабилизируется; после этого — processing/runtime. Добавлять crates по одному, со сборкой без default features и dependency checks.
6. Для каждого шага сохранить golden/corpus тесты, feature matrix, `cargo test` с `--no-default-features` и целевые benchmarks. Рефакторинг структуры не должен незаметно менять формат, точность времени, цвет, память или поведение EOS.

## Что пока не делать

Не создавать crate на codec, не вводить динамические плагины, общий граф/JIT, собственный async runtime или единый mega-trait. Не копировать в core системные зависимости CUDA/Metal/wgpu/libav. Не «DRY-ить» стандартные реализации друг об друга: кодеки и контейнеры похожи по форме, но различаются семантикой и требованиями корректности.
