# Changelog

## 1.3.0

- In Signals, drag across the chart and press **Ctrl+C** to copy matching spreadsheet rows without leaving the chart. Choose **Copy with headers** to include column names.
- Open **Linked table** to highlight matching rows below the chart. Click a row to move the chart cursor, or Shift-click another row to mark the interval.
- Choose the source when comparing recordings. Copies follow the table’s sort order, row filters and column finder, and exclude intervals hidden across the chart.

## 1.2.0

- Drop multiple files from Explorer as one batch, with a preview of the filenames and whether the drop will open or add sources.
- Mask a selected chart interval or keep just that range without changing source data. Remove display filters above the chart.
- Hold Space and drag to pan without switching tools, or page through a recording with Page Up and Page Down. The chart toolbar’s **?** lists gestures.
- Search and sort table rows, filter by an exact value or missing data, hide and restore rows, and copy values without display rounding. Table filters are saved in sessions.

## 1.1.0

Documentation, and logs that open correctly when their units are written in less common ways.

### Documentation

- A [user guide](docs/USER_GUIDE.md) covering every feature, setting and shortcut, and a [quick start](docs/QUICK_START.md) touring the features that save the most manual work. Both ship in the release archive and as a separate documentation download.
- The release archive also includes `nvidia-smi-two-gpus.csv`, an nvidia-smi log with two GPUs that is split into one source per card when opened.

### Opening files

- A units row with units the app does not know (`s, bar, deg, L/min, W`) no longer replaces the column names. Previously the real header was skipped as preamble and the units became the names.
- Logger-style units after an underscore (`Power_W`, `VDD_V`, `Time_s`, `Clock_MHz`, `VDD_mA`, `Load_pct`) are recognised, so such logs get a time axis, panes by unit and energy. Names such as `Phase_A`, `Temp_min` and the wind components `Wind_V` and `Wind_W` are left alone.
- Unix timestamps in seconds, milliseconds, microseconds or nanoseconds in a time-named column (`timestamp`, `ts_ms`) are read as dates instead of large numbers.

### Fixes

- Units are shown in one spelling everywhere. The sidebar, legend values, Table view headers and spectrum units used the file's spelling (`degC`, `RPM`) while pane titles and statistics showed `°C` and `rpm`.
- Channel counts match the channel list. The sidebar counter included the hidden index column, and the source card and status bar counted text columns, which cannot be plotted.
- Formulas accept the name shown in the channel list (`{Power}` for `Power_W`). A name that two channels share is reported instead of silently picking one, and the formula suggestions insert the full column name in that case.
- `--export` arranges files as the window does: interleaved devices are split into one source per device and separate recordings are aligned at their start.
- No console window opens next to the app when it is started from Explorer on Windows 11 24H2 and later; on older Windows it closes as soon as the app starts. Scripts and terminals still wait for `--export` and receive its output and exit code.

## 1.0.0

A complete redesign around one idea: open a log and immediately see something worth reading.

### Chart

- New chart engine: stacked panes grouped by unit, a shared time axis, live values for every series under the cursor, a crosshair across panes and an overview strip of the whole recording.
- Smooth with millions of samples: per-pixel min/max decimation keeps every spike visible while drawing only what the screen can show.
- Drag to select a range, wheel to zoom, right-drag to pan, double-click to fit, <kbd>Alt</kbd>+arrows to step back and forward through views. Pane actions for log scale, fit Y, include zero, lock Y, maximize and remove.
- Time axes read like clocks and dates; elapsed seconds read as `m:ss`, sub-second captures in ms, µs or ns; numbers use thousands separators and SI prefixes where they help. Log axes label 2× and 5× steps across a few decades.
- Flags such as thermal throttling are drawn as steps labelled No/Yes.
- Panes with many series keep a compact legend; hovering the pane lists every value.

### Finding and reading data

- Smart first view: the time axis and the channels an engineer usually looks first are selected automatically (package power, effective clock, package temperature for CPU logs).
- Channel browser grouped by unit with fuzzy search, sparklines, units and multi-source availability badges.
- Statistics dock for the selection, the visible range or everything: min, mean, max, std, percentiles, RMS, slope, time above threshold, energy in J/kJ/Wh and more; sortable and copyable for Excel.
- Comparing runs: separate recordings opened together are aligned at their start automatically (with Undo) and labelled by what differs in their names (`eco`, `performance`); offset them in time and compare their statistics against a reference run with Δ and Δ% per statistic.
- Logs that interleave several devices row by row (nvidia-smi, Intel PTAT, turbostat) are split into one source per device automatically, named after the device (with Undo).
- Source operations: merge sources on a common X, stack rows, transpose, split by any column; generated sources are rebuilt when a session is opened.

### Import

- Much more robust delimited-text import: encoding detection (UTF-8, UTF-16, Windows-1252), delimiter and decimal-comma detection, metadata preambles, units rows, LibreHardwareMonitor headers, repeated header rows, unit-suffixed values, Yes/No flags, merged Date + Time columns and inferred day/month order.
- New reader for MSI Afterburner `.hml` logs. Telemetry `.txt`/`.log` files are no longer mistaken for simulation formats.
- Columns such as `charge [C]` are read as coulombs (A·s) instead of degrees Celsius.
- Loading happens in the background with progress; problems are listed instead of interrupting.

### Tools

- New channel dialog with templates (sum, difference, ratio, efficiency, rate of change, running energy, moving average) and a live preview; new formula functions `cumtrapz` and `movmean`.
- Processing editor with typed forms for every step, saved and loaded as JSON.
- Analyze window: curve fitting with overlays, damping estimation, fatigue equivalent loads and a statistics report, all limited to the selected range when there is one.
- Inspector (<kbd>Ctrl</kbd>+<kbd>I</kbd>) for series colours, widths, dashes and panes; marks (points, regions, events, reference lines) edited in the axis' own time format; and filters that hide samples outside chosen ranges without changing the data.
- 2D field view with colormaps, polar projection and export; files that only contain fields open in it directly.

### Sharing and workflow

- Figure export with live preview: PNG, SVG (text as outlines), PDF and EPS, light or dark, any size and resolution; copy the figure to the clipboard in one keystroke.
- Data export of the plotted channels or all columns, for everything, the visible range or the selection.
- Python script export that reproduces the chart.
- Sessions (`.dvsession`) save files, channels, panes, styles, marks, processing and the view.
- Command palette (<kbd>Ctrl</kbd>+<kbd>K</kbd>), keyboard shortcuts for everything common, follow mode for files that are still being written.
- New look: Inter typography with tabular figures, dark and light themes that follow Windows, and the new rustDatView logo and icon.

### Removed

- The settings preset and draft-recovery system. Preferences are now ordinary settings, and everything about a piece of work is saved explicitly as a session.
- macOS and Linux release archives. Releases are built for Windows; the source still builds elsewhere.

## 0.1.1

- Native Windows and macOS release binaries.
- Start from default settings; restoring previous settings is explicit.

## 0.1.0

- First Rust implementation of pyDatView.
