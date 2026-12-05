//! Multi-instance window grid layout planner, converged with HejjéTrac.
//!
//! Computes non-overlapping logical window positions and inner sizes across
//! macOS, Windows, and Linux displays, accounting for OS work-area insets
//! (menu bar, Dock, taskbar, panels) and window titlebar/frame decorations.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{fmt, str::FromStr};

pub const MAX_GRID_DIMENSION: usize = 16;
pub const MAX_GRID_CELLS: usize = 64;
pub const MIN_TILE_INNER: f32 = 96.0;
pub const MAX_WINDOW_DIMENSION: f32 = 8192.0;
pub const MAX_POSITION_ABS: f32 = 1_000_000.0;
pub const DEFAULT_GAP: f32 = 6.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    #[default]
    Grid,
    Cascade,
    Free,
}

impl fmt::Display for LayoutMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Grid => "grid",
            Self::Cascade => "cascade",
            Self::Free => "free",
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GridSpec {
    #[default]
    Auto,
    Fixed {
        columns: usize,
        rows: usize,
    },
    Off,
}

impl GridSpec {
    pub fn parse(value: &str) -> Result<Self, String> {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if ["off", "none", "free"]
            .iter()
            .any(|v| trimmed.eq_ignore_ascii_case(v))
        {
            return Ok(Self::Off);
        }
        let (cols_str, rows_str) = trimmed
            .split_once('x')
            .or_else(|| trimmed.split_once('X'))
            .or_else(|| trimmed.split_once('×'))
            .ok_or_else(|| {
                format!(
                    "Invalid grid {value:?}: expected 'auto', 'off', or COLSxROWS (e.g. 2x2, 4x4)"
                )
            })?;
        let columns: usize = cols_str
            .trim()
            .parse()
            .map_err(|_| format!("Invalid grid column count in {value:?}"))?;
        let rows: usize = rows_str
            .trim()
            .parse()
            .map_err(|_| format!("Invalid grid row count in {value:?}"))?;
        if !(1..=MAX_GRID_DIMENSION).contains(&columns) || !(1..=MAX_GRID_DIMENSION).contains(&rows)
        {
            return Err(format!(
                "Grid dimensions must be 1..={MAX_GRID_DIMENSION} (got {columns}x{rows})"
            ));
        }
        Ok(Self::Fixed { columns, rows })
    }

    /// Resolve `(columns, rows)` for `count` windows, or `None` when disabled or too small.
    pub fn dimensions(self, count: usize) -> Option<(usize, usize)> {
        if count == 0 || count > MAX_GRID_CELLS {
            return None;
        }
        match self {
            Self::Off => None,
            Self::Auto => {
                let cols = square_columns(count);
                let rows = count.div_ceil(cols);
                Some((cols, rows))
            }
            Self::Fixed { columns, rows } => {
                (columns >= 1 && rows >= 1 && columns * rows >= count).then_some((columns, rows))
            }
        }
    }
}

impl fmt::Display for GridSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Auto => f.write_str("auto"),
            Self::Off => f.write_str("off"),
            Self::Fixed { columns, rows } => write!(f, "{columns}x{rows}"),
        }
    }
}

impl FromStr for GridSpec {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for GridSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for GridSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// 0-based cell assignment `slot` out of `total` slots (`--grid-slot SLOT/TOTAL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridSlot {
    pub slot: usize,
    pub total: usize,
}

impl GridSlot {
    pub fn new(slot: usize, total: usize) -> Result<Self, String> {
        if !(1..=MAX_GRID_CELLS).contains(&total) {
            return Err(format!("Grid total must be 1..={MAX_GRID_CELLS}"));
        }
        if slot >= total {
            return Err(format!(
                "Grid slot {slot} is out of bounds for {total} total slot(s)"
            ));
        }
        Ok(Self { slot, total })
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        let (slot_str, total_str) = value.trim().split_once('/').ok_or_else(|| {
            format!("Invalid --grid-slot {value:?}: expected SLOT/TOTAL (e.g. 0/4)")
        })?;
        let slot: usize = slot_str
            .trim()
            .parse()
            .map_err(|_| format!("Invalid slot index in {value:?}"))?;
        let total: usize = total_str
            .trim()
            .parse()
            .map_err(|_| format!("Invalid total slots in {value:?}"))?;
        Self::new(slot, total)
    }
}

impl fmt::Display for GridSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.slot, self.total)
    }
}

impl FromStr for GridSlot {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Usable logical desktop rectangle excluding OS bars/docks.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkArea {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl WorkArea {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn from_origin_size(origin: [f32; 2], size: [f32; 2]) -> Self {
        Self {
            x: origin[0],
            y: origin[1],
            width: size[0],
            height: size[1],
        }
    }

    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= MIN_TILE_INNER
            && self.height >= MIN_TILE_INNER
    }

    pub fn contains_rect(&self, pos: [f32; 2], size: [f32; 2]) -> bool {
        pos[0] >= self.x - 1e-3
            && pos[1] >= self.y - 1e-3
            && pos[0] + size[0] <= self.right() + 1e-3
            && pos[1] + size[1] <= self.bottom() + 1e-3
    }
}

/// Planned logical outer position and inner viewport size for one grid cell.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tile {
    pub slot: usize,
    pub col: usize,
    pub row: usize,
    pub columns: usize,
    pub rows: usize,
    pub outer_pos: [f32; 2],
    pub inner_size: [f32; 2],
}

impl Tile {
    pub fn outer_size(&self, decorations: [f32; 2]) -> [f32; 2] {
        [
            self.inner_size[0] + decorations[0].max(0.0),
            self.inner_size[1] + decorations[1].max(0.0),
        ]
    }
}

/// Nearest-square column count matching HejjéTrac (`ceil(sqrt(n))`):
/// `1->1`, `2->2`, `3..=4->2`, `5..=6->3`, `7..=9->3`, `10..=12->4`, `13..=16->4`.
pub fn square_columns(count: usize) -> usize {
    (count.clamp(1, MAX_GRID_CELLS) as f32).sqrt().ceil() as usize
}

/// Typical native window frame `[horizontal_border, titlebar_and_vertical_border]` in logical points.
pub fn default_decorations(os: &str) -> [f32; 2] {
    match os {
        "macos" => [0.0, 28.0],
        "windows" => [16.0, 39.0],
        _ => [4.0, 34.0],
    }
}

/// Conservative usable work area on a monitor at `[0, 0]`, reserving menu bar, Dock, taskbar, or panels.
pub fn default_work_area(monitor_size: [f32; 2], os: &str) -> WorkArea {
    default_work_area_at([0.0, 0.0], monitor_size, os)
}

/// Conservative usable work area on a monitor with top-left `origin` (supports negative multi-monitor coordinates).
pub fn default_work_area_at(origin: [f32; 2], monitor_size: [f32; 2], os: &str) -> WorkArea {
    let (left, top, right, bottom) = match os {
        // macOS menu bar / notch at top (25..38 pt) and Dock at bottom.
        "macos" => (4.0, 38.0, 4.0, 56.0),
        // Windows taskbar at bottom (~48 pt).
        "windows" => (4.0, 4.0, 4.0, 48.0),
        // Linux top bar + bottom/dock margin.
        _ => (4.0, 32.0, 4.0, 36.0),
    };
    let w = (monitor_size[0] - left - right).max(MIN_TILE_INNER);
    let h = (monitor_size[1] - top - bottom).max(MIN_TILE_INNER);
    WorkArea::new(origin[0] + left, origin[1] + top, w, h)
}

/// Adjust `work_area` when the OS window manager clamped a requested top-left position
/// (for example macOS notch menu bar or Ubuntu left dock).
pub fn refine_work_area_for_clamp(
    work_area: WorkArea,
    requested_outer: [f32; 2],
    observed_outer: [f32; 2],
) -> WorkArea {
    let dx = (observed_outer[0] - requested_outer[0]).max(0.0);
    let dy = (observed_outer[1] - requested_outer[1]).max(0.0);
    if dx <= 0.5 && dy <= 0.5 {
        return work_area;
    }
    WorkArea::new(
        work_area.x + dx,
        work_area.y + dy,
        (work_area.width - dx).max(MIN_TILE_INNER),
        (work_area.height - dy).max(MIN_TILE_INNER),
    )
}

/// Plan `count` non-overlapping tiles inside `work_area`. Returns empty if `work_area`
/// or `columns * rows` cannot fit every tile at `>= 96x96` logical inner points.
pub fn plan_grid(
    work_area: WorkArea,
    count: usize,
    columns: Option<usize>,
    rows: Option<usize>,
    decorations: [f32; 2],
    gap: f32,
) -> Vec<Tile> {
    if count == 0 || count > MAX_GRID_CELLS || !work_area.is_valid() {
        return Vec::new();
    }
    if columns.is_some_and(|c| c == 0 || c > MAX_GRID_DIMENSION)
        || rows.is_some_and(|r| r == 0 || r > MAX_GRID_DIMENSION)
    {
        return Vec::new();
    }
    let cols = columns.unwrap_or_else(|| {
        rows.map(|r| count.div_ceil(r))
            .unwrap_or_else(|| square_columns(count))
    });
    if !(1..=MAX_GRID_DIMENSION).contains(&cols) {
        return Vec::new();
    }
    let rows = rows.unwrap_or_else(|| count.div_ceil(cols));
    if !(1..=MAX_GRID_DIMENSION).contains(&rows) || cols * rows < count {
        return Vec::new();
    }
    let dec_w = if decorations[0].is_finite() {
        decorations[0].clamp(0.0, 64.0)
    } else {
        0.0
    };
    let dec_h = if decorations[1].is_finite() {
        decorations[1].clamp(0.0, 96.0)
    } else {
        32.0
    };
    let gap = if gap.is_finite() {
        gap.clamp(0.0, 64.0)
    } else {
        DEFAULT_GAP
    };
    let cell_w = ((work_area.width - gap * (cols - 1) as f32) / cols as f32).floor();
    let cell_h = ((work_area.height - gap * (rows - 1) as f32) / rows as f32).floor();
    let inner_w = (cell_w - dec_w).floor().min(MAX_WINDOW_DIMENSION);
    let inner_h = (cell_h - dec_h).floor().min(MAX_WINDOW_DIMENSION);
    if inner_w < MIN_TILE_INNER || inner_h < MIN_TILE_INNER {
        return Vec::new();
    }
    (0..count)
        .map(|slot| {
            let col = slot % cols;
            let row = slot / cols;
            Tile {
                slot,
                col,
                row,
                columns: cols,
                rows,
                outer_pos: [
                    work_area.x + col as f32 * (cell_w + gap),
                    work_area.y + row as f32 * (cell_h + gap),
                ],
                inner_size: [inner_w, inner_h],
            }
        })
        .collect()
}

/// Plan the single tile for `slot` (`slot/total`) under `spec`.
pub fn plan_slot(
    work_area: WorkArea,
    spec: GridSpec,
    slot: GridSlot,
    decorations: [f32; 2],
    gap: f32,
) -> Option<Tile> {
    let (cols, rows) = spec.dimensions(slot.total)?;
    let mut tiles = plan_grid(
        work_area,
        slot.total,
        Some(cols),
        Some(rows),
        decorations,
        gap,
    );
    (slot.slot < tiles.len()).then(|| tiles.swap_remove(slot.slot))
}

/// Diagonal cascade position for ad-hoc multi-window launches (`index = 0, 1, 2, ...`),
/// wrapping cleanly inside `work_area` so new windows never hide off-screen or pile on `[0, 0]`.
pub fn cascade_offset(
    index: usize,
    work_area: WorkArea,
    inner_size: [f32; 2],
    decorations: [f32; 2],
) -> [f32; 2] {
    let step = 32.0_f32;
    let outer_w = inner_size[0].max(MIN_TILE_INNER) + decorations[0].max(0.0);
    let outer_h = inner_size[1].max(MIN_TILE_INNER) + decorations[1].max(0.0);
    let slack_x = (work_area.width - outer_w).max(0.0);
    let slack_y = (work_area.height - outer_h).max(0.0);
    let max_steps_x = (slack_x / step).floor() as usize;
    let max_steps_y = (slack_y / step).floor() as usize;
    let period = max_steps_x.min(max_steps_y) + 1;
    let k = index % period.max(1);
    let band = (index / period.max(1)) % 4;
    let x = (work_area.x + k as f32 * step + band as f32 * 16.0).min(work_area.x + slack_x);
    let y = (work_area.y + k as f32 * step).min(work_area.y + slack_y);
    [x, y]
}

/// Parse `--window-size WxH` in logical points (`96..=8192` per axis).
pub fn parse_window_size(value: &str) -> Result<[f32; 2], String> {
    let (w_str, h_str) = value
        .trim()
        .split_once('x')
        .or_else(|| value.trim().split_once('X'))
        .or_else(|| value.trim().split_once('×'))
        .ok_or_else(|| {
            format!("Invalid window size {value:?}: expected WIDTHxHEIGHT (e.g. 480x360)")
        })?;
    let w: f32 = w_str
        .trim()
        .parse()
        .map_err(|_| format!("Invalid width in {value:?}"))?;
    let h: f32 = h_str
        .trim()
        .parse()
        .map_err(|_| format!("Invalid height in {value:?}"))?;
    if !w.is_finite()
        || !h.is_finite()
        || !(MIN_TILE_INNER..=MAX_WINDOW_DIMENSION).contains(&w)
        || !(MIN_TILE_INNER..=MAX_WINDOW_DIMENSION).contains(&h)
    {
        return Err(format!(
            "Window size must be {MIN_TILE_INNER}x{MIN_TILE_INNER} through {MAX_WINDOW_DIMENSION}x{MAX_WINDOW_DIMENSION}"
        ));
    }
    Ok([w, h])
}

/// Parse `--window-position X,Y` in logical points (`±1_000_000`, allowing negative multi-monitor coordinates).
pub fn parse_window_position(value: &str) -> Result<[f32; 2], String> {
    let (x_str, y_str) = value.trim().split_once(',').ok_or_else(|| {
        format!("Invalid window position {value:?}: expected X,Y (e.g. 0,24 or -1920,0)")
    })?;
    let x: f32 = x_str
        .trim()
        .parse()
        .map_err(|_| format!("Invalid X coordinate in {value:?}"))?;
    let y: f32 = y_str
        .trim()
        .parse()
        .map_err(|_| format!("Invalid Y coordinate in {value:?}"))?;
    if !x.is_finite() || !y.is_finite() || x.abs() > MAX_POSITION_ABS || y.abs() > MAX_POSITION_ABS
    {
        return Err(format!(
            "Window position must be finite and within ±{MAX_POSITION_ABS} logical points"
        ));
    }
    Ok([x, y])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects_overlap(a_pos: [f32; 2], a_size: [f32; 2], b_pos: [f32; 2], b_size: [f32; 2]) -> bool {
        let eps = 1e-3;
        a_pos[0] + eps < b_pos[0] + b_size[0]
            && b_pos[0] + eps < a_pos[0] + a_size[0]
            && a_pos[1] + eps < b_pos[1] + b_size[1]
            && b_pos[1] + eps < a_pos[1] + a_size[1]
    }

    #[test]
    fn square_columns_matches_hejjetrac_progression() {
        assert_eq!(
            (1..=16).map(square_columns).collect::<Vec<_>>(),
            vec![1, 2, 2, 2, 3, 3, 3, 3, 3, 4, 4, 4, 4, 4, 4, 4]
        );
    }

    #[test]
    fn one_through_sixteen_rigs_fit_without_overlap_across_displays_and_oses() {
        let displays = [
            ([0.0, 0.0], [1920.0, 1080.0]),
            ([0.0, 0.0], [1440.0, 900.0]),
            ([0.0, 0.0], [2560.0, 1440.0]),
            ([0.0, 0.0], [3440.0, 1440.0]),
            ([-1920.0, -120.0], [1920.0, 1080.0]),
        ];
        for (origin, monitor) in displays {
            for os in ["macos", "windows", "linux"] {
                let work = default_work_area_at(origin, monitor, os);
                let dec = default_decorations(os);
                for count in 1..=16 {
                    let tiles = plan_grid(work, count, None, None, dec, DEFAULT_GAP);
                    assert_eq!(
                        tiles.len(),
                        count,
                        "failed to fit {count} rigs on {monitor:?} ({os})"
                    );
                    for (i, tile) in tiles.iter().enumerate() {
                        assert_eq!(tile.slot, i);
                        assert!(tile.inner_size[0] >= MIN_TILE_INNER);
                        assert!(tile.inner_size[1] >= MIN_TILE_INNER);
                        let outer = tile.outer_size(dec);
                        assert!(
                            work.contains_rect(tile.outer_pos, outer),
                            "tile {tile:?} (outer {outer:?}) escaped {work:?} on {os}"
                        );
                        for prev in &tiles[..i] {
                            assert!(
                                !rects_overlap(
                                    tile.outer_pos,
                                    outer,
                                    prev.outer_pos,
                                    prev.outer_size(dec),
                                ),
                                "tiles {prev:?} and {tile:?} overlap on {monitor:?} ({os})"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fixed_grids_slots_and_insufficient_cells_behave_predictably() {
        let work = WorkArea::new(0.0, 32.0, 1912.0, 1012.0);
        let spec = GridSpec::parse("4x4").unwrap();
        assert_eq!(spec.to_string(), "4x4");
        let full = plan_grid(work, 16, Some(4), Some(4), [0.0, 28.0], 6.0);
        let partial = plan_grid(work, 6, Some(4), Some(4), [0.0, 28.0], 6.0);
        assert_eq!(partial.len(), 6);
        assert_eq!(
            partial[5].outer_pos, full[5].outer_pos,
            "reserved 4x4 grid keeps exact cell coordinates even when only 6 rigs are open"
        );
        let slot = GridSlot::parse("5/6").unwrap();
        let single = plan_slot(work, spec, slot, [0.0, 28.0], 6.0).unwrap();
        assert_eq!(single, partial[5]);

        assert!(plan_grid(work, 5, Some(2), Some(2), [0.0, 28.0], 6.0).is_empty());
        assert_eq!(GridSpec::parse("auto").unwrap(), GridSpec::Auto);
        assert_eq!(GridSpec::parse("OFF").unwrap(), GridSpec::Off);
        assert!(GridSpec::parse("0x4").is_err());
        assert!(GridSpec::parse("17x2").is_err());
        assert!(GridSlot::parse("4/4").is_err());
        assert!(GridSlot::parse("0/0").is_err());
    }

    #[test]
    fn cli_window_size_position_and_cascade_bounds_validate() {
        assert_eq!(parse_window_size("480x360").unwrap(), [480.0, 360.0]);
        assert_eq!(parse_window_size("96x96").unwrap(), [96.0, 96.0]);
        for bad in ["95x96", "96x95", "8193x400", "NaNx300", "400xinf", "400"] {
            assert!(parse_window_size(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_window_position("-1920,24").unwrap(), [-1920.0, 24.0]);
        for bad in ["1000001,0", "0,NaN", "12"] {
            assert!(parse_window_position(bad).is_err(), "{bad}");
        }

        let work = default_work_area_at([-1440.0, 0.0], [1440.0, 900.0], "macos");
        let dec = default_decorations("macos");
        let inner = [600.0, 480.0];
        let p0 = cascade_offset(0, work, inner, dec);
        let p1 = cascade_offset(1, work, inner, dec);
        assert_ne!(p0, p1);
        for i in 0..24 {
            let pos = cascade_offset(i, work, inner, dec);
            assert!(work.contains_rect(pos, [inner[0] + dec[0], inner[1] + dec[1]]));
        }

        let clamped = refine_work_area_for_clamp(
            WorkArea::new(0.0, 0.0, 1440.0, 900.0),
            [0.0, 0.0],
            [0.0, 37.0],
        );
        assert_eq!(clamped, WorkArea::new(0.0, 37.0, 1440.0, 863.0));
    }
}
