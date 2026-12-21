# GPU-Downgrader-RS (`dxgi-gpu-spoofer`)

<p align="center">
  <strong>DirectX 12 / DXGI proxy DLL in pure Rust for emulating lower-tier GPUs during testing</strong><br>
  <strong>Прокси-библиотека DirectX 12 / DXGI на чистом Rust для эмуляции слабых видеокарт</strong>
</p>

<p align="center">
  <a href="#русский">Русский</a> •
  <a href="#english">English</a> •
  <a href="#gta-vice-city--the-definitive-edition-test">Benchmark / Тест</a> •
  <a href="#profiles--профили">Profiles / Профили</a> •
  <a href="#build--сборка">Build / Сборка</a>
</p>

---

## GTA Vice City – The Definitive Edition Test

| Game / Игра | Baseline / Без прокси | With `dxgi.dll` / С прокси | Delta / Разница |
| --- | :---: | :---: | :---: |
| **GTA Vice City – The Definitive Edition** | **60 FPS** | **47 FPS** | **−13 FPS (−21.7%)** |

> **EN:** Measured in a real in-game run of *GTA Vice City – The Definitive Edition* using the compiled `x86_64-pc-windows-msvc` release build (`378 KiB`). You can optionally note your host GPU, active `gpu_spoof.ini` profile, and graphics preset here after publishing.
>
> **RU:** Результат реального запуска *GTA Vice City – The Definitive Edition* с релизной сборкой `dxgi.dll` (`x86_64-pc-windows-msvc`, `378 КиБ`). При публикации можно дописать свою реальную видеокарту, выбранный профиль из `gpu_spoof.ini` и настройки графики.

---

<a name="русский"></a>
## Русский

### Что это такое
**GPU-Downgrader-RS** (`dxgi-gpu-spoofer`) — прокси-библиотека `dxgi.dll` для Windows x64, написанная на чистом Rust (единственная внешняя зависимость — официальный крейт `windows v0.62` на Windows-таргете). Библиотека перехватывает создание DXGI-фабрик и D3D12-устройств, подменяя характеристики видеокарты, жёстко ограничивая бюджет видеопамяти (VRAM), эмулируя медленный сегмент `3.5 + 0.5 ГБ` на GTX 970, замедляя крупные выделения под узкую шину памяти и понижая поддерживаемые возможности DirectX 12.

Проект предназначен для локального тестирования поведения игр, стриминга текстур и fallback-веток рендерера на бюджетных и устаревших видеокартах **без замены железа**.

### Ключевые возможности
- **Прозрачный прокси `dxgi.dll` (Windows 10/11 x64):** все **20** стандартных экспортов `C:\Windows\System32\dxgi.dll` по именам (без хрупких ординалов):
  - **4 перехватываемых:** `CreateDXGIFactory`, `CreateDXGIFactory1`, `CreateDXGIFactory2`, `DXGIGetDebugInterface1`.
  - **16 passthrough-трамплинов** на `x86_64` `global_asm!`, генерируемых `build.rs` из `exports.def` с сохранением всех GPR/XMM-аргументов.
- **Подмена паспорта GPU (`IDXGIAdapter*`):** подмена `Description`, `VendorId`, `DeviceId`, `SubSysId`, `Revision`, `DedicatedVideoMemory`, а также `QueryVideoMemoryInfo` (локальный бюджет VRAM) только для дискретных адаптеров NVIDIA.
- **Контроль VRAM и `E_OUTOFMEMORY`:**
  - отслеживание локальных выделений через перехват `D3D12CreateDevice` (чисто-Rust PE32+ x64 IAT-хукер, без хрупкого inline-детуринга) и `ID3D12Device::CreateCommittedResource{,1,2,3}` / `CreateHeap{,1}`;
  - учёт времени жизни ресурсов через `SetPrivateDataInterface` (`VramLifetimeToken`, RAII);
  - возврат `E_OUTOFMEMORY` при превышении жёсткого лимита VRAM.
- **Сегментная память GTX 970 (3.5 + 0.5 ГБ):** при выходе за `3584 MiB` в медленный хвост `512 MiB` симулируется падение пропускной способности (`196.0 GB/s → 28.0 GB/s`).
- **Эмуляция узкой шины (`bus_throttle_factor`):** пропорциональная задержка для крупных выделений (`> 4 MiB`), комбинированный лимит паузы ограничен `50 мс`.
- **Понижение фич D3D12 (`CheckFeatureSupport`):**
  - отключение **FP16** (`OPTIONS4::Native16BitShaderOpsSupported`),
  - отключение **Raytracing** (`OPTIONS5::RaytracingTier`),
  - отключение **VRS** (`OPTIONS6::VariableShadingRateTier`),
  - отключение **Mesh Shaders** и **Sampler Feedback** (`OPTIONS7`),
  - ограничение **Shader Model** (`6.0` / `6.2`) и **Feature Level** (`12_1`).
- **Автоконфиг `gpu_spoof.ini`:** создаётся автоматически рядом с `dxgi.dll` при первом запуске игры (подробные комментарии на русском, совместим с `;` и `#`, fallback-чтение устаревшего `gpu_spoof.toml`, CRLF для Блокнота).
- **Безопасная сводка при выходе (`DLL_PROCESS_DETACH`):** записывает итоговый блок статистики в `gpu_spoof.log` только по lock-free атомикам и `Mutex::try_lock()` (без риска дедлока под loader lock).

### Быстрый старт (Windows x64)
1. Поместите `dxgi.dll` (и при желании готовый `gpu_spoof.ini`) в папку с главным `.exe` 64-битной игры (для Unreal Engine обычно `<Игра>\<Проект>\Binaries\Win64\`).
2. Откройте `gpu_spoof.ini` и выберите профиль в строке `profile = "gtx960_4gb"`.
3. Запустите игру — рядом появится `gpu_spoof.log`. После выхода в конец файла запишется итоговая сводка:
   - эмулируемый GPU, `DeviceId` и лимит VRAM;
   - пиковое использование VRAM (MiB и % от бюджета);
   - количество отказов `E_OUTOFMEMORY`;
   - для GTX 970 — объём (MiB) и суммарная задержка (ms) аллокаций в медленном 0.5 GB сегменте;
   - список заблокированных аппаратных фич (`FP16`, `VRS`, `Mesh Shaders`, `Shader Model` и т. д.).

> ⚠️ **Важно:** не используйте подменённый `dxgi.dll` в онлайн-играх с античитами (EAC, BattlEye, Vanguard и т. п.). Для работы требуется установленный **Microsoft Visual C++ Redistributable 2015–2022 (x64)** (`VCRUNTIME140.dll`).

---

<a name="english"></a>
## English

### Overview
**GPU-Downgrader-RS** (`dxgi-gpu-spoofer`) is a Windows x64 `dxgi.dll` proxy written in pure Rust with only one external dependency (`windows v0.62` on Windows targets). It intercepts DXGI factory creation and D3D12 device calls to spoof adapter identity, enforce strict VRAM budgets, model the GTX 970's split `3.5 + 0.5 GB` memory pool, throttle large transfers for narrower memory buses, and clamp D3D12 hardware capabilities.

Built for testing how games, texture streamers, and renderer fallbacks behave on older or lower-tier GPUs **without swapping hardware**.

### Key Features
- **Full `dxgi.dll` proxy (Windows 10/11 x64):** exports all **20** standard `C:\Windows\System32\dxgi.dll` symbols by name (no brittle ordinals):
  - **4 intercepted:** `CreateDXGIFactory`, `CreateDXGIFactory1`, `CreateDXGIFactory2`, `DXGIGetDebugInterface1`.
  - **16 passthrough trampolines:** `x86_64` `global_asm!` tail-jump stubs generated by `build.rs` from `exports.def`, preserving all GPR/XMM arguments.
- **Adapter Identity Spoofing (`IDXGIAdapter*`):** overrides `Description`, `VendorId`, `DeviceId`, `SubSysId`, `Revision`, `DedicatedVideoMemory`, and `QueryVideoMemoryInfo` budgets for discrete NVIDIA adapters.
- **Strict VRAM Tracking & `E_OUTOFMEMORY`:**
  - hooks `D3D12CreateDevice` via a pure-Rust PE32+ x64 IAT hooker (plus `GetProcAddress` forwarding) rather than fragile inline detours;
  - tracks local VRAM across `CreateCommittedResource{,1,2,3}` and `CreateHeap{,1}` with `SetPrivateDataInterface` RAII lifetime tokens;
  - returns `E_OUTOFMEMORY` when allocations exceed the hard VRAM ceiling.
- **GTX 970 `3.5 + 0.5 GB` Pool Model:** slows allocations overflowing past `3584 MiB` into the `512 MiB` tail segment (`196.0 GB/s → 28.0 GB/s`).
- **Memory-Bus Throttling (`bus_throttle_factor`):** adds proportional latency on large transfers (`> 4 MiB`), combined stall capped at `50 ms` outside the tracker mutex.
- **D3D12 Capability Downgrade (`CheckFeatureSupport`):** clamps **FP16** (`OPTIONS4`), **Raytracing** (`OPTIONS5`), **VRS** (`OPTIONS6`), **Mesh Shaders / Sampler Feedback** (`OPTIONS7`), **Shader Model** (`6.0` / `6.2`), and **Feature Level** (`12_1`).
- **Zero-config Bootstrap (`gpu_spoof.ini`):** auto-created next to `dxgi.dll` on first launch via `create_new(true)` (never overwrites an existing `.ini` or legacy `gpu_spoof.toml`; supports `;` and `#` comments).
- **Loader-Lock-Safe Exit Summary (`DLL_PROCESS_DETACH`):** writes a session summary block to `gpu_spoof.log` reading only lock-free atomics and `Mutex::try_lock()`.

### Quick Start (Windows x64)
1. Place `dxgi.dll` (and optionally `gpu_spoof.ini`) next to the game's 64-bit `.exe` (for Unreal Engine titles, typically `<Game>\<Project>\Binaries\Win64\`).
2. Edit `profile = "gtx960_4gb"` in `gpu_spoof.ini` if you want a different preset.
3. Launch the game. Runtime diagnostics and the shutdown summary are written to `gpu_spoof.log`.

> ⚠️ **Warning:** do not use proxy DLLs with anti-cheat protected online games (EAC, BattlEye, Vanguard, etc.). Requires **Microsoft Visual C++ Redistributable 2015–2022 (x64)**.

---

<a name="profiles--профили"></a>
## Profiles / Профили

All profiles use `VendorId = 0x10DE`, `Feature Level 12_1`, and `supports_fp16 = false` (plus Raytracing / Mesh Shaders / VRS / Sampler Feedback disabled).

| Profile ID (aliases) | GPU | `DeviceId` | VRAM / Budget | Bandwidth | Shader Model | `bus_throttle_factor` |
| --- | --- | :---: | :---: | :---: | :---: | :---: |
| **`gtx960_4gb`** *(default)* | NVIDIA GeForce GTX 960 | `0x1401` | 4096 / 3840 MiB | 112.2 GB/s | `6.0` | `1.4x` |
| **`gtx970_4gb`** (`gtx970_35_05`, `gtx970`) | NVIDIA GeForce GTX 970 | `0x13C2` | 4096 MiB (`3584` fast + `512` slow) | `196.0` / `28.0` GB/s | `6.0` | `1.0x` |
| **`gtx1050ti_4gb`** | NVIDIA GeForce GTX 1050 Ti | `0x1C82` | 4096 / 3840 MiB | 112.1 GB/s | `6.2` | `1.4x` |
| **`gtx1060_mobile`** (`gtx1060_mobile_6gb`, `gtx1060m`) | NVIDIA GeForce GTX 1060 Mobile | `0x1C20` | 6144 / 5760 MiB | 192.0 GB/s | `6.2` | `1.0x` |
| **`gt1030_2gb`** | NVIDIA GeForce GT 1030 | `0x1D01` | 2048 / 1920 MiB | 48.0 GB/s | `6.2` | `2.5x` |

Legacy `gpu_spoof.toml` is still accepted as a fallback if `gpu_spoof.ini` is absent. Individual fields can be tweaked under `[overrides]` in `gpu_spoof.ini`.

---

## Project Layout / Структура проекта

| File / Файл | Lines | Role / Назначение |
| --- | ---: | --- |
| `Cargo.toml` | 37 | Crate manifest (`dxgi-gpu-spoofer v0.1.0`, `cdylib` `dxgi`, `windows v0.62`, LTO release profile) |
| `build.rs` | 240 | Parses `exports.def`, emits linker `/DEF:` arg, generates 16 `x86_64` `global_asm!` trampolines |
| `exports.def` | 32 | Win10/11 x64 `dxgi.dll` export list (20 exports by name) |
| `src/lib.rs` | 128 | `DllMain` (`gpu_spoof.ini` bootstrap + detach summary) and 4 intercepted DXGI exports |
| `src/proxy.rs` | 160 | Lazy loader for real `C:\Windows\System32\dxgi.dll` and cold trampoline resolver |
| `src/config.rs` | 1,248 | Zero-dependency INI/TOML parser, 5 GPU presets, `[overrides]`, `gpu_spoof.ini` auto-generation |
| `src/logger.rs` | 420 | Thread-safe `gpu_spoof.log` writer and lock-free shutdown summary formatter |
| `src/dxgi_logic.rs` | 209 | Pure DXGI descriptor/budget helpers and unit tests |
| `src/dxgi_hooks.rs` | 1,575 | COM wrappers for `IDXGIFactory*` / `IDXGIAdapter*` and `QueryVideoMemoryInfo` interception |
| `src/vram_limiter.rs` | 874 | Atomic VRAM tracker, GTX 970 `3.5 + 0.5 GB` pool model, `bus_throttle_factor`, RAII reservations |
| `src/feature_downgrade.rs` | 497 | `ID3D12Device::CheckFeatureSupport` downgrader (`OPTIONS4..7`, `SHADER_MODEL`, `FEATURE_LEVELS`) |
| `src/d3d12_hooks.rs` | 2,922 | Pure-Rust PE32+ x64 IAT hooker, `SpoofedD3D12Device`, VRAM lifetime tokens |
| **Total (code / build / def)** | **8,342** | **`src/*.rs`: 8,033 lines** |

Config templates included at the repository root: `gpu_spoof.ini` (active recommended template with Russian comments) and `gpu_spoof.toml` (legacy fallback template).

---

<a name="build--сборка"></a>
## Build / Сборка

### On Windows (MSVC)
```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc
```
Output: `target\x86_64-pc-windows-msvc\release\dxgi.dll` (~378 KiB, `PE32+` x86-64 DLL, 20/20 exports).

### Via GitHub Actions
A ready-to-use workflow is included at `.github/workflows/build-windows.yml`. Push to GitHub and download the built `dxgi-dll-windows-x64` artifact directly from the **Actions** tab (includes `dxgi.dll` and `gpu_spoof.ini`).

### Unit Tests (pure modules, cross-platform)
```bash
RUSTFLAGS="-D warnings" cargo check
```
Pure logic modules (`config`, `dxgi_logic`, `feature_downgrade`, `vram_limiter`, `logger`) include 28 unit tests verifying INI/TOML parsing, `gpu_spoof.ini` auto-generation, UTF-16 adapter descriptor writes, budget clamping, GTX 970 slow-segment penalties, bus throttling, D3D12 feature clamping, and shutdown summary formatting.

---

## Sample Session Summary / Пример сводки в `gpu_spoof.log`

```text
[2026-12-21 15:10:00.456] [INFO] [pid=1337] ================= GPU-Downgrader-RS Session Summary =================
[2026-12-21 15:10:00.456] [INFO] [pid=1337] Emulated GPU       : NVIDIA GeForce GTX 970 (profile=`gtx970_35_05`, VendorId=0x10DE, DeviceId=0x13C2)
[2026-12-21 15:10:00.456] [INFO] [pid=1337] VRAM Limit         : 4096 MiB dedicated (3584 MiB fast @ 196.0 GB/s + 512 MiB slow @ 28.0 GB/s, enforce=true)
[2026-12-21 15:10:00.456] [INFO] [pid=1337] Peak VRAM Used     : 3840.00 MiB (107.1% of 3584 MiB budget; active_at_exit=19)
[2026-12-21 15:10:00.456] [INFO] [pid=1337] E_OUTOFMEMORY Hits : 4
[2026-12-21 15:10:00.456] [INFO] [pid=1337] GTX 970 Slow 0.5GB : 320.00 MiB allocated in slow segment, 24.75 ms total penalty delay, 3 segment entries
[2026-12-21 15:10:00.456] [INFO] [pid=1337] Blocked (Intercept): FP16, VRS, Mesh Shaders, Raytracing, Shader Model <= 6.0
[2026-12-21 15:10:00.456] [INFO] [pid=1337] Blocked (Policy)   : FP16, VRS, Mesh Shaders, Sampler Feedback, Raytracing, Shader Model <= 6.0, Feature Level <= 12_1
[2026-12-21 15:10:00.456] [INFO] [pid=1337] =======================================================================
```
## Credits / Благодарности
Built with assistance from [Arena.ai](https://arena.ai) (Agent Mode) and Gemini.  
Разработано при помощи [Arena.ai](https://arena.ai) (Agent Mode) и Gemini.
