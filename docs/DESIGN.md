# Applesauce Desktop — Design (v1)

A macOS app for transparent APFS/HFS+ file compression: pick the folders that matter, see exactly what is and isn't compressed, and let a scheduled agent keep new files compressed — all built on the existing `applesauce` crates, unmodified.

| | |
|---|---|
| **Based on** | applesauce 0.8.8 / applesauce-core 0.4.12 (crates.io) |
| **Target** | macOS 13+ |
| **Stack** | SwiftUI · Rust agent · SQLite |
| **License** | GPL-3.0-or-later (inherited) |
| **Date** | 2026-08-09 |

**At a glance**

- **Shell**: Native SwiftUI app — real AppKit dialogs and chrome; a pure IPC client, no Rust inside the GUI process.
- **Background work**: `applesauced` LaunchAgent — headless agent owns all disk mutation and schedules; GUI is a client.
- **State**: SQLite catalog — per-file compression status, rules, run history, savings snapshots.
- **Disk logic**: Unmodified crates — `applesauce` / `applesauce-core` / `resource-fork` consumed from crates.io as-is.

---

## 1. Product definition

Applesauce Desktop turns a one-shot CLI into a resident space manager. The user designates **managed locations** — folders (or single files) they want kept compressed — refines them with per-item include/exclude choices, and the app does the rest: an initial compression pass, a live status view of every file's compression state, and a recurring background job that compresses whatever is new or changed since the last run.

### Goals

- **Selection:** add/remove managed folders; tri-state include/exclude down to individual files; glob-based exclusion rules and presets.
- **Visibility:** per-file and per-folder compression status (compressed / ready / won't compress / excluded / error), on-disk vs. logical size, savings history over time.
- **Volume-wide view:** global stats per volume — what share of the volume's files and used space is compressed, and how much compression is saving overall — from periodic, throttled measurement scans (§4).
- **Recurrence:** per-location schedules run by a background agent even when the app window is closed, gated on power, thermal, and disk conditions.
- **Trust:** live per-file progress, pause/cancel at any time, verify-before-replace on by default for unattended runs, complete run/error history.
- **Zero upstream changes:** the compression, decompression, and info logic is exactly the published crates.

### Non-goals

- Not a disk-usage explorer (no DaisyDisk-style treemap browsing). Volume-level numbers are aggregates from measurement scans (§4); per-file browsing stays scoped to managed locations.
- No system-wide "compress everything" mode; the deny-list in §9 stands.
- No Mac App Store distribution — GPL licensing and the required file-system entitlements both rule it out (§9).
- No Windows/Linux: the crates compile only for macOS/iOS, and decmpfs compression is a macOS concept.

### What "keeping the disk logic as-is" means concretely

The app lives in a **new repository** and depends on `applesauce = "0.8"` and `applesauce-core = "0.4"` from crates.io. No fork, no patches, no `[patch.crates-io]`. Every byte that touches user files flows through the crates' public API. Where the API has gaps (cancellation, per-file selection), the app designs around them at its own layer — §2 inventories exactly how.

---

## 2. What the crates already give us

The `applesauce` crate's public surface is small but almost perfectly shaped for a GUI. Its `Progress`/`Task` callback traits are a ready-made event stream, and its scanner already skips already-compressed files by a single `stat` flag check — which is what makes recurring runs naturally incremental.

| Library API | What it does | How the app uses it |
|---|---|---|
| `FileCompressor::recursive_compress(paths, kind, min_ratio, level, progress, verify)` | Blocking, internally multithreaded compress of files/dirs. Accepts plain file paths as well as directories. Preserves file and directory mtimes; atomically swaps via same-volume temp files. | The job executor's only mutation entry point, called once per *work unit* (§5). |
| `FileCompressor::recursive_decompress(paths, manual, progress, verify)` | Reverse operation. | "Decompress" context action; first phase of algorithm migration. |
| `Progress` / `Task` traits | `file_task(path, size)` → per-file handle with `increment(bytes)`; plus `file_skipped(path, SkipReason)`, `error(path, msg)`, `not_compressible_enough(path)`. | Implemented by an `EventBridge` that feeds the UI event stream *and* writes truth back into the catalog (§4). |
| `Stats` | Atomic counters: file counts, logical size, on-disk before/after, incompressible count. | Absorbed into per-run summaries and the savings history chart. |
| `info::get(path)` | Full per-file report: `UF_COMPRESSED`, on-disk vs stat size, decmpfs xattr contents, resource-fork size, xattr totals. | The file inspector panel; spot re-checks after jobs. |
| `info::get_recursive(path)` | Aggregate folder report (files, compressed count, sizes). | "Add location" preview and periodic savings snapshots. |
| `compressor::Kind` | LZFSE (default), ZLIB (levels 1–12), LZVN. | Per-location algorithm setting; level slider shown only for ZLIB. |
| `SkipReason` | Why a file wasn't touched: already compressed, hard link, empty, ≥4 GiB, unsupported fs, xattr conflict… | Persisted per file; rendered as human-readable status and history drill-downs. |

### Gaps in the API, and how the app bridges them without touching the crates

| Gap | Consequence | Bridge (app layer) |
|---|---|---|
| No cancellation or pause — `recursive_compress` runs to completion | Can't stop a multi-hour run mid-flight through the API | **Work-unit dispatch**: the engine enumerates files itself and feeds the compressor bounded units per call; pause/cancel take effect between units (§5). `FileCompressor` is reused across calls, so its thread pools stay warm. |
| No per-file selection — a directory arg means "everything under it" | Tri-state checkboxes impossible via dir args alone | Same mechanism: fully-included subtrees are passed as directories (full library fidelity), partially-included ones as explicit file lists. |
| Blocking call | Would freeze a naive UI thread | Executor runs on a dedicated thread; all UI communication is via the event bus. |
| Fixed internal thread pools (compressors = cores, 8 readers, 16 writers) | No in-API "gentle mode" | Whole-process QoS instead: agent runs at Utility QoS, scheduled runs optionally `IOPOL_THROTTLE` + launchd `LowPriorityBackgroundIO` (§6). |
| `Volumes` type is private, so `info::get_file_info` isn't callable externally | Can't reuse the lib's volume-capability check | The catalog scanner classifies from `stat` alone (flags, size) plus its own one-per-volume `getattrlist` capability check — the same syscall the lib uses internally. Final say stays with the lib at execution time; its `SkipReason` callbacks correct the catalog. |
| No savings estimation | Can't preview "what would this save?" cheaply | Optional (M4): sample file blocks and run them through `applesauce_core`'s in-memory compressors — same codecs, no disk writes. |

> **The load-bearing insight:** compressed files carry `UF_COMPRESSED` in their stat flags, and the library skips them after a single `stat`. A scheduled re-run over an already-compressed tree is therefore just a fast parallel directory walk — *recurring recompression is incremental for free*, no bookkeeping required for correctness. The catalog (§4) exists for the UI and for planning efficiency, not for correctness.

---

## 3. System architecture

Three parts, one owner of the disk. A shared `engine` crate holds all logic (catalog, planner, executor, scheduler, event bus). The `applesauced` LaunchAgent hosts the engine so scheduled jobs run with the window closed. The SwiftUI GUI is a pure client over a local socket — it renders state and issues commands, contains no Rust at all, and can quit at any time without affecting a running job.

```mermaid
flowchart LR
    subgraph GUI["Applesauce Desktop.app — SwiftUI + AppKit (no Rust)"]
        UI["NSStatusItem extra · native dialogs<br/>stateless — renders engine events"]
    end

    subgraph Agent["applesauced (LaunchAgent, headless)"]
        subgraph Engine["engine crate"]
            CAT["catalog (scan, classify, cache)"]
            EXEC["planner + executor"]
            SCHED["scheduler + condition gates"]
            BUS["event bus + IPC server"]
        end
    end

    subgraph Crates["existing crates — unmodified, from crates.io"]
        AS["applesauce (FileCompressor, info)"]
        CORE["applesauce-core · resource-fork"]
    end

    DISK[("APFS / HFS+<br/>decmpfs xattr + resource fork")]
    DB[("SQLite catalog<br/>WAL · Application Support")]
    LD["launchd"]
    FSE["FSEvents"]

    UI -- "JSON-RPC / UDS" --> Agent
    Agent -. "event push" .-> UI
    EXEC -- "compress(unit)" --> AS
    AS -. "Progress callbacks" .-> BUS
    AS --> CORE
    CORE -- "read · compress · atomic rewrite" --> DISK
    Engine <--> DB
    LD -. "keeps agent alive, starts at login" .-> Agent
    FSE -. "change stream per location" .-> CAT
```

*Fig. 1 — Process architecture. Only the agent touches disk; the GUI is a socket client. Dashed arrows are notifications flowing back (events, callbacks, wake-ups); solid arrows are commands and data.*

### Why native SwiftUI (and why it costs almost nothing extra)

Native dialogs and chrome are a requirement: NSOpenPanel for choosing folders, Finder-faithful drag-and-drop, an NSStatusItem menu-bar extra, real macOS focus, menus, and keyboard behavior. The architecture makes this cheap — because every operation flows through the agent's socket, the GUI never links the Rust crates, so there is *no FFI layer to build or maintain*. The shell is plain SwiftUI over AppKit, and the platform frameworks cover what a cross-platform shell would otherwise bundle: SwiftUI `Table` for the file view, Swift Charts for savings history, UserNotifications, ServiceManagement for login items, Sparkle for updates.

| Option | Pros | Why / why not |
|---|---|---|
| **SwiftUI + AppKit, IPC client to the Rust agent** ✅ chosen | Fully native dialogs, chrome, and behavior; zero FFI thanks to the agent boundary; Swift Charts/Table fit the product exactly | Two languages in the repo — acceptable, since the boundary is a versioned JSON protocol, not linked code |
| SwiftUI + UniFFI, engine linked in-process | No IPC hop for the UI | An FFI layer to generate and maintain across the Progress callbacks and event stream — and disk work must live in the agent anyway for schedules to outlive the GUI, so in-process linkage buys nothing |
| Tauri 2 + TypeScript UI | One language everywhere; small binary; tray/updater built in | Rejected: dialogs aside, a WebView UI never fully matches AppKit tables, menus, and focus behavior — the native requirement rules it out |
| Electron + CLI sidecar | Familiar web tooling | 150 MB+ runtime and the least native feel of all options |
| Menu-bar-only app, no agent | Simplest possible ship | Schedules die when the user quits the app; no path to "recompresses recurringly" as a guarantee |

### Repository layout

```
applesauce-desktop/               (new repo, GPL-3.0-or-later)
├── crates/
│   ├── engine/          catalog, planner, executor, scheduler, events
│   ├── agent/           applesauced binary: hosts engine, IPC server, launchd glue
│   └── ipc/             protocol types (serde) + JSON Schema export for Swift codegen
├── mac/                 Xcode project: SwiftUI app, embeds applesauced in the bundle
│   └── IPCKit/          Swift package: Codable protocol types, UDS client, event stream
└── Cargo.toml           [workspace.dependencies] applesauce = "0.8"
```

**The agent exists from M1.** During early milestones the app launches it as a plain child process; M3 merely promotes it to a login-registered LaunchAgent via `SMAppService`. The GUI is written against the socket protocol from day one, so the daemon promotion is a supervision change, not a rewrite — and exactly one binary ever needs disk permissions (§9). Protocol types are defined once in Rust and mirrored into Swift `Codable` structs via JSON Schema codegen, checked in CI so the two sides can't drift.

---

## 4. Selection model & catalog

### Managed locations and rules

A **location** is a root path plus its settings: algorithm, ZLIB level, minimum compression ratio (default 0.95, as the CLI), verify flag, schedule, and condition overrides. Under a location, selection is a **rule list** evaluated by nearest-ancestor-wins:

- The root is implicitly *included*.
- Toggling a tri-state checkbox on a file or folder writes a path rule (`include`/`exclude` on a relative path).
- Glob rules (e.g. `**/node_modules/**`, `*.sparsebundle`) apply after path rules, exclude-only.
- Shipped preset toggles: *already-compressed media* (mp4/heic/jpg/zip/…, saves CPU that min-ratio would otherwise burn), *developer churn* (node_modules, target/, .git/objects), *VM & disk images*.

The effective include set is a pure function of (rules, tree) — computed in the engine, unit-tested exhaustively, and shown live in the UI as the tri-state column.

### The catalog

SQLite (WAL) in `~/Library/Application Support/Applesauce/catalog.db`. It caches classification so the UI is instant and planning is cheap; it is *advisory* — the library re-decides per file at execution time, and its verdicts flow back in through the `Progress` callbacks.

```
roots      (id, path UNIQUE, name, volume_uuid, algo, zlib_level,
            min_ratio, verify, schedule_json, conditions_json,
            paused, fsevents_last_id, created_at, last_run_at)
rules      (id, root_id, pattern, match 'path'|'glob', action 'include'|'exclude')
entries    (root_id, rel_path, is_dir, size, mtime_ns, on_disk_size,
            state 'compressed'|'ready'|'wont'|'excluded'|'error',
            reason, scanned_at, PRIMARY KEY (root_id, rel_path))
runs       (id, root_id, trigger 'manual'|'schedule'|'fsevents', started_at,
            finished_at, status, files_seen, files_compressed, files_skipped,
            bytes_logical, bytes_before, bytes_after, error_count)
run_errors (run_id, path, message)
snapshots  (root_id, taken_at, logical_bytes, physical_bytes)   -- savings chart
volumes    (uuid, mount_point, name, capacity_bytes, measure_schedule_json)
volume_snapshots (volume_uuid, taken_at, files, compressed_files,
                  logical_bytes, physical_bytes, free_bytes,
                  partial, skipped_dirs)                        -- volume trend
```

Sizing: entries are ~200 bytes/row, so a million-file location costs ~200 MB of catalog. Acceptable; for pathological roots a per-location *lite mode* stores only directory aggregates and classifies files on demand.

### Scanning: three tiers, cheapest first

1. **Fast pass (default):** parallel `jwalk` walk, one `lstat` per file. Classifies from stat alone: `UF_COMPRESSED` → compressed; empty or ≥ 4 GiB → won't compress; `SF_DATALESS` → skipped (iCloud placeholder, §9); volume capability (one cached `getattrlist` per volume) → won't compress; else *ready*. No xattr reads — those edge cases (pre-existing decmpfs/resource-fork xattrs, hard links) surface at job time as `SkipReason`s and are written back.
2. **Incremental (steady state):** an FSEvents stream per location, resumed from `fsevents_last_id`, marks dirty subtrees; only those get re-walked. Works across agent restarts because event IDs are replayable.
3. **Deep inspect (on demand):** `info::get(path)` when the user opens the inspector — decmpfs type, xattr sizes, resource-fork size, exact on-disk footprint.

### Volume-wide statistics

macOS exposes no "how compressed is this volume" API — `statfs` reports capacity and free space, nothing about savings. So global stats are a first-class **measurement job**: the fast-pass walker pointed at the volume root, accumulating files, compressed files, logical bytes (`st_size`), and physical bytes (`st_blocks × 512`) into a `volume_snapshots` row. Mechanics:

- **Boot volume:** scans `/System/Volumes/Data` — the sealed system snapshot is read-only and can't be compressed by us anyway, and scanning the Data volume avoids double-counting through firmlinks. Other volumes scan from their mount point.
- **One device only:** the walk never crosses `st_dev` boundaries, so nested mounts and external disks don't pollute the numbers; each volume is measured on its own.
- **Read-only and gated:** it's a normal queue job — AC/thermal gates apply, I/O is throttled, cancellation checkpoints at directory granularity — but it never mutates anything, inside or outside managed locations. It appears in History as a measurement run.
- **Honest when blind:** without Full Disk Access some subtrees are unreadable; they're skipped, counted, and the snapshot is flagged *partial* ("measured 92% of used space") rather than silently wrong.
- **Suggestions for free:** the measurement keeps the top-N directories by uncompressed bytes, which powers a Dashboard hint — "largest uncompressed folders: ~/Library/Developer (18 GB), …" — each one click away from becoming a managed location.

Default cadence: weekly per volume, plus "Measure now" on demand. The dashboard combines the latest snapshot with live `statfs`: a used/free capacity bar, "compression is saving *X* GB — *Y*% of used space", "*Z*% of files compressed", and a trend line across snapshots.

---

## 5. Job execution

The executor's contract: *inside* a library call, fidelity — the crates do exactly what the CLI does today, including mtime preservation and atomic same-volume swaps. *Between* library calls, control — pause, cancel, checkpointing, and re-planning live in the gaps. The planner sizes the gaps.

```mermaid
flowchart LR
    Q["Catalog query<br/>state = ready ∧ included<br/>∧ mtime older than quiet window"]
    P["Planner<br/>fully-included subtree → dir unit<br/>partial dir → file batch ≤ 1 000"]
    UQ["unit queue<br/>dir ~/Dev/proj-a · 850 files · dir ~/Dev/proj-b"]
    E["Executor (one job at a time)<br/>recursive_compress(unit, …)<br/>FileCompressor reused: pools stay warm"]
    CP{"checkpoint<br/>after each unit:<br/>pause · cancel · re-plan"}
    BUS["Event bus<br/>Progress/Task → typed events"]
    CATW[("catalog")]
    UI["UI / IPC"]

    Q --> P --> UQ --> E
    E --> CP
    CP -- "next unit" --> E
    E -. "per-file Progress callbacks" .-> BUS
    CP -. "unit finished: absorb Stats, re-stat entries" .-> BUS
    BUS --> CATW
    BUS --> UI
```

*Fig. 2 — Work-unit dispatch. Cancellation granularity is the unit — a few seconds of work — while everything inside a unit is the untouched library path. Directory units preserve even parent-folder mtimes (the library's own walker handles that); file-batch units are used only where the user's selection splits a folder, at the cost of that folder's mtime being updated.*

The executor in ~15 lines of intent:

```rust
let mut fc = FileCompressor::new();          // one per job; pools reused across units
for unit in plan.units() {
    match ctl.state() {                       // checkpoint
        Cancelled => break,
        Paused    => ctl.wait_resume(),
        Running   => {}
    }
    let stats = fc.recursive_compress(
        unit.paths(), root.kind, root.min_ratio, root.level,
        &bridge,                              // EventBridge: impl Progress
        root.verify,
    );
    run.absorb(&stats);
    catalog.refresh(&unit);                   // re-stat → sizes, UF_COMPRESSED
    ipc.emit(Event::UnitDone { run: run.summary() });
}
```

The `EventBridge` implements `Progress`: `file_task` opens a per-file progress record (path, size) that `increment` updates at byte granularity for the Activity view; `file_skipped` writes the `SkipReason` into the catalog (this is how hard links, xattr conflicts, and "not compressible enough" become visible states in the UI without the scanner ever reading xattrs); `error` appends to `run_errors` and raises a UI event. Events are coalesced to ≤ 30 Hz per file before crossing the IPC boundary.

### Queueing

One job runs at a time — the library already saturates cores and disk. A small priority queue orders the rest: manual actions preempt (pause, not cancel) scheduled runs; scheduled runs for different locations queue FIFO.

### Decompression and algorithm migration

"Decompress" is the same pipeline with `recursive_decompress`. Changing a location's algorithm (e.g. ZLIB → LZFSE) is an explicit, confirmed **migration job**: decompress-unit then compress-unit, interleaved per unit so the transient disk-space cost is bounded by one unit's logical size; a free-space preflight requires headroom of at least the largest unit before starting.

---

## 6. Recurring compression

The scheduler answers one question per location: *is now a good time to sweep?* Because sweeps are incremental (§2), the cost of answering "yes" on an unchanged tree is a fast walk — so the design biases toward sweeping and lets the condition gates protect the user's battery and foreground work.

- **Schedules** per location: `interval` (every N hours), `daily HH:MM`, `weekly day+time`, or `continuous` — FSEvents-triggered, debounced 5 min after the last change in a subtree, then swept.
- **The agent is resident** (launchd `KeepAlive`): idles at ~0% CPU / <30 MB, wakes on its own timers and FSEvents. launchd restarts it on crash; missed schedules (machine asleep) coalesce to one run on wake.
- **Runs are recorded** (runs table + a savings snapshot) and optionally announced via a notification when savings exceed a threshold or errors occurred.

```mermaid
flowchart TD
    W["Wake<br/>schedule timer, or FSEvents + 5 min quiet"]
    DUE{"sweep due?"}
    G1{"on AC power?<br/>(+ not Low Power Mode)"}
    G2{"thermal ≤ fair?<br/>(NSProcessInfo)"}
    G3{"free disk ≥ min?<br/>(statfs)"}
    G4{"no TM backup?<br/>(optional gate)"}
    RUN["enqueue sweep job<br/>→ executor (Fig. 2) → run record, snapshot, notification"]
    DEF["defer + backoff<br/>retry 15m → 1h → next slot"]

    W --> DUE
    DUE -- no --> SLEEP["sleep"]
    DUE -- yes --> G1 --> G2 --> G3 --> G4
    G4 -- all pass --> RUN
    G1 -- fail --> DEF
    G2 -- fail --> DEF
    G3 -- fail --> DEF
    G4 -- fail --> DEF
    DEF -. retry .-> W
```

*Fig. 3 — Scheduler gates. Gating happens at job start **and** at every unit checkpoint — unplugging the laptop mid-sweep pauses the job at the next checkpoint (seconds away) and resumes when conditions clear.*

### launchd registration

The agent ships inside the app bundle (`Contents/Library/LaunchAgents`) and is registered with `SMAppService.agent(plistName:)`, so "Allow in Background" shows the app's own name in System Settings and uninstalling the app unregisters it.

```xml
<key>Label</key>             <string>com.example.applesauced</string>
<key>BundleProgram</key>     <string>Contents/MacOS/applesauced</string>
<key>KeepAlive</key>         <true/>
<key>ProcessType</key>       <string>Background</string>
<key>LowPriorityBackgroundIO</key> <true/>
```

Scheduled runs additionally lower their own disk-I/O priority via `setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_THROTTLE)`; manual "Compress Now" runs skip the throttle. QoS stays at Utility rather than Background so a sweep doesn't get starved for hours on efficiency cores.

### What "recompress" means over time

- **Steady state:** new and modified files lose `UF_COMPRESSED` when rewritten by apps; the sweep picks them up. Unchanged files cost one stat each.
- **Settings change:** min-ratio or verify changes apply to future sweeps only. Algorithm change is the explicit migration job (§5) — never done silently by a schedule.
- **Previously "not compressible enough" files:** retried only when size or mtime changes (the catalog remembers the verdict), so sweeps don't burn CPU re-proving incompressibility.

---

## 7. Desktop experience

Five surfaces: **Dashboard**, **Locations** (one screen per managed root), **Activity**, **History**, **Settings**, plus a menu-bar extra. The Location screen is where users live:

```
┌───────────────┬──────────────────────────────────────────────────────────────┐
│ ◱ Dashboard   │  ~/Developer      41.2 GB saved · 78% compressed · 128 410   │
│ ◷ Activity ①  │                                            [ Compress Now ]  │
│ ☰ History     │  [All] [Compressed 99 851] [Ready 24 502] [Excluded] [Err 2] │
│ ⚙ Settings    │ ─────────────────────────────────────────────────────────────│
│               │  ☑ proj-a/            Compressed        12.4 GB  5.1 GB  59% │
│ LOCATIONS     │  ◪ proj-b/            Ready · 4 210 f   31.0 GB 29.8 GB   4% │
│ ▸ ~/Developer │  ☐   node_modules/    Excluded (preset)   2.1 GB  2.1 GB   — │
│   78% · 41 GB │  ☑   design-final.mp4 Won't compress      1.8 GB  1.8 GB   — │
│ ▸ ~/Docs/Arch │  ☑ notes.md           Compressed · LZFSE   84 KB   28 KB 67% │
│   96% · 19 GB │  ☑ vm-image.raw       Error · read failed  6.0 GB  6.0 GB  — │
│ ＋ Add…       │ ─────────────────────────────────────────────────────────────│
│               │  Schedule: daily 03:00 · LZFSE · verify on │ Next: tonight   │
└───────────────┴──────────────────────────────────────────────────────────────┘
```

*Fig. 4 — Location screen wireframe. Tri-state checkboxes write selection rules; status chips come from the catalog; "Won't compress" carries the library's `SkipReason` as a tooltip. A SwiftUI `Table` over paged catalog queries — 100k-row folders scroll at 60 fps.*

### Status vocabulary

`Compressed` (green) · `Ready` (blue) · `Excluded` (grey outline) · `Won't compress` (grey) · `Error` (red)

Five states, one word each, colored semantically. "Won't compress" bundles every `IncompressibleReason`/`SkipReason` — empty, ≥ 4 GiB, hard-linked, unsupported volume, xattr conflict, didn't meet min-ratio — with the specific reason on hover and in the inspector.

### The other surfaces, briefly

- **Dashboard:** headline "total space reclaimed" number; per-location logical-vs-on-disk bars; savings-over-time area chart from snapshots (Swift Charts); upcoming sweeps list. A **Volumes** section per volume: capacity bar (live `statfs`), "compression saves X GB — Y% of used space", "Z% of files compressed", trend line, largest-uncompressed-folders hints, and a "Measure now" button (§4).
- **Activity:** the running job — overall byte progress, currently-in-flight files with per-file bars (fed by `Task::increment`), throughput, ETA, Pause/Cancel; the queue beneath.
- **History:** runs table (trigger, duration, files, bytes saved, errors) with drill-down into per-file errors and skip summaries grouped by reason.
- **Settings:** compression defaults for new locations, condition gates, notification rules, launch-at-login, updates. Advanced: catalog maintenance, lite mode, I/O throttle toggle.
- **Menu-bar extra:** NSStatusItem with state icon (idle / sweeping with a subtle progress arc), total saved, next sweep, per-location "Sweep Now", "Pause 1 hour", "Open Applesauce".
- **Onboarding:** explain transparent compression in one screen (files stay byte-identical to apps; the Finder shows the same sizes; this is the same mechanism macOS uses for system files) → pick first folder via NSOpenPanel (volume support check + `info::get_recursive` preview: "≈ 34 GB logical, 12% already compressed") → choose a schedule preset. Drag-and-drop onto the window or Dock icon also adds a location.

Notifications: one per finished scheduled sweep *only if* savings exceeded a threshold or errors occurred; manual runs notify on completion when the window is closed. Never more than one notification per location per day.

---

## 8. IPC protocol

JSON-RPC 2.0 over a unix domain socket (`~/Library/Application Support/Applesauce/agent.sock`, mode 0600), newline-delimited. Server-initiated notifications carry the event stream. The protocol is versioned with a `hello` exchange; the GUI refuses to drive a newer agent than itself and offers to restart it after updates. On the Swift side, IPCKit wraps an `NWConnection` over the socket and exposes the event stream as an `AsyncSequence`; XPC was considered but plain UDS keeps the agent pure Rust and the protocol testable from any client (including a debug CLI).

| Method | Purpose |
|---|---|
| `roots.list / add / update / remove` | Manage locations; `add` returns the initial `get_recursive` preview before committing. |
| `rules.set(root, rules[])` | Replace selection rules; triggers effective-set recompute and a `catalog.changed` event. |
| `catalog.query(root, prefix, filter, cursor)` | Paged entries for the virtualized table; aggregates per directory. |
| `catalog.rescan(root)` | Force a fast-pass rescan. |
| `volumes.list` · `volumes.measure(uuid)` | Known volumes with latest snapshot + live `statfs`; start a measurement job. |
| `jobs.start(root \| paths, op)` · `jobs.pause / resume / cancel(id)` | Manual operations; ops: compress, decompress, migrate. |
| `system.status` | Current gate readings (power, thermal, free disk), agent version, queue. |
| *events* → `job.started/progress/file/skip/finished`, `scan.progress`, `catalog.changed`, `schedule.next`, `volume.snapshot` | Push notifications; per-file progress coalesced to ≤ 30 Hz. |

---

## 9. Safety, permissions & edge cases

The library already carries the hard safety properties: same-volume temp files with atomic swap, mtime preservation, hard-link refusal, symlink non-traversal, and optional read-back verification. The app adds policy on top:

- **Verify on by default for unattended runs.** Manual runs expose the toggle; scheduled sweeps keep it on unless the user explicitly opts out per location.
- **Quiet window:** sweeps skip files modified in the last 15 minutes (configurable) — don't compress what's actively being written. The next sweep gets them.
- **iCloud placeholders:** files with `SF_DATALESS` are never enqueued — compressing one would force a download. Shown as "Won't compress · not downloaded".
- **Deny-list:** `/System`, `/Library`, `/private`, the app's own support dir, Time Machine mounts, and any non-APFS/HFS+ volume can't be added as locations. `/Applications` and `~/Library` are allowed but gated behind an "I understand" confirmation.
- **Time Machine honesty:** rewriting a file makes the next backup re-copy it, and local snapshots can hold freed space for up to 24 h. The post-run summary labels savings "reclaimed (may be held by local snapshots)" the first time this applies.
- **Crash recovery:** the run journal marks in-flight units; on agent restart, those units are re-scanned (cheap) rather than trusted. The library's atomicity means a killed job leaves originals intact.

### Permissions (TCC)

Compressing inside Desktop/Documents/Downloads triggers per-folder TCC prompts; broad use effectively wants **Full Disk Access**. Onboarding detects `EPERM` on a probe and deep-links `x-apple.systempreferences:…Privacy_AllFiles` with guidance. Because all disk access flows through the agent from M1 on, **exactly one binary ever needs the grant** — the GUI needs nothing beyond its NSOpenPanel-conferred access for previews. TCC attribution for the launchd-spawned agent (vs. child-process launch) must still be validated in the M0 spike.

### Licensing & distribution

The GUI process links no GPL code, but the agent does, and app + agent ship and function as one work — so the release is GPL-3.0-or-later as a whole. Distribution: notarized DMG via GitHub Releases + Homebrew cask, Sparkle for in-app updates. Not sandboxed (FDA-style workflows and `fchflags` across user files sit poorly with the sandbox, and MAS is off the table anyway).

---

## 10. Performance & testing

### Budgets

| Metric | Target | Notes |
|---|---|---|
| Fast-pass rescan, 1 M files (warm) | < 60 s | jwalk parallel stat walk; Apple silicon + SSD |
| Incremental rescan after small change | < 1 s | FSEvents-scoped subtree walk |
| Whole-volume measurement, 2 M files | < 6 min (throttled) | read-only stat walk, directory checkpoints |
| Agent idle footprint | < 30 MB · ~0% CPU | resident LaunchAgent |
| Job overhead vs. bare CLI | ≤ 5% | unit batching + event bridge cost |
| UI table scroll, 100 k rows | 60 fps | SwiftUI Table, paged catalog queries |
| Pause/cancel latency | ≤ one unit (~seconds) | checkpoint spacing is the planner's knob |

### Test strategy

- **Engine unit tests:** rule resolution (property-based: random rule sets vs. a naive oracle), planner unit-sizing, scheduler with a mocked clock and fake condition sources.
- **Integration on real APFS:** temp-dir fixtures mirroring the library's own test style — compress/verify/decompress round-trips, catalog convergence after jobs, FSEvents replay after simulated restarts. CI on macOS runners.
- **Chaos:** SIGKILL the agent mid-job, then assert originals intact (library guarantee) and catalog self-heals on rescan; unplug-power simulation flips gates mid-run and must pause at the next checkpoint.
- **Manual matrix before each release:** iCloud placeholder folders, hard-link farms, a ≥ 4 GiB file, a FAT-formatted USB volume, Time Machine running during a sweep.

---

## 11. Delivery plan

| Milestone | Scope | Exit criteria | Est. |
|---|---|---|---|
| **M0 — Spike** | Engine skeleton; work-unit dispatch through the public API; EventBridge; TCC attribution experiment for the agent | Compress a 50 GB folder with pause/cancel from a test harness; measured overhead ≤ 5%; TCC answer documented | 1 wk |
| **M1 — Usable app** | SwiftUI shell + IPCKit; applesauced hosting the engine (child-process supervision); add/remove locations; fast-pass catalog + Location table; manual compress/decompress with live Activity view | Daily-drivable for manual use; catalog survives restarts; protocol codegen wired into CI | 4 wk |
| **M2 — Recurrence** | In-app scheduler + condition gates; menu-bar extra; notifications; History + Dashboard with snapshots; volume measurement job + Volumes section | Schedules fire reliably while the app runs; gates verifiably defer/pause; a volume snapshot renders on the Dashboard | 2–3 wk |
| **M3 — Agent promotion** | SMAppService LaunchAgent registration; FSEvents incremental scanning; continuous mode | Quit the GUI mid-sweep → sweep completes; login-to-sweep works with window never opened | 2 wk |
| **M4 — Polish & ship** | Algorithm migration job; savings estimator; exclusion presets; onboarding; Sparkle updater; notarized DMG + Homebrew cask | Public beta | 2–3 wk |

Total: roughly 11–13 weeks of focused work. M1 is the earliest point the app is genuinely useful; every milestone after it ships independently.

---

## 12. Open questions

1. **Audience:** personal tool or public release? Public raises the bar on onboarding, updater, and the TCC story; personal could ship M2 and stop.
2. **Name:** "Applesauce" needs the upstream author's blessing if released publicly under that name (trademark-ish courtesy, since the repo is Dr-Emann's); otherwise pick a sibling name.
3. **Minimum macOS:** 13 assumed — SMAppService and Swift Charts both want it; dropping to 12 means hand-rolled `launchctl` registration and a custom chart view.
4. **Continuous mode default:** opt-in per location (assumed) or the flagship default? Opt-in is the conservative call for v1 battery perception.
5. **Upstream contributions:** if cancellation or a public `Volumes`/estimation API ever lands upstream, the engine simplifies — worth a friendly issue, but nothing here depends on it.

---

*Applesauce Desktop design v1 · builds on `applesauce 0.8.8 / applesauce-core 0.4.12 / resource-fork 0.3.10`, all unmodified · GPL-3.0-or-later*
