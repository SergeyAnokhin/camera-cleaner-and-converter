//! The share of alarms: how often a zone would "fire" with nothing worth recording going on.
//!
//! Definition (stage D of the collaboration plan): the share of the sampled daytime clips of an epoch in which something
//! moved inside the counted cells. The counted cells are the cells of the 32x18 motion grid that lie in a "plausible"
//! zone (every cell when the epoch has none), outside the "noise" zones and outside the corners of the frame (the time
//! stamp, a logo). A clip fires when the largest group of connected moving cells in the counted cells is as big as the
//! calm threshold of the blocks (`BlockParams::calm_day`, the same number the cleaning policy uses for `zblob_max`).
//!
//! The clips come from the zone scouting stage (`scout_clips`): their maps are made from the raw video, not hidden by an
//! automatic mask, so the answer for any zones is **instant** (no video is read): moving a corner of a zone only means
//! counting again over at most a few dozen small maps. `ui/alarm.js` repeats the same few lines in the browser for the
//! live count while a zone is dragged; the numbers below are sent to it so the two cannot drift apart.
//!
//! The per-clip maps of the motion stage (`motion.map`) are not used: they are averaged over the whole clip, a person who
//! crosses a cell in a second leaves nothing in them, while the policy's own `zblob_max` is a per-pair number that cannot
//! be recomputed for other zones.

use crate::{blocks, motion, providers, shift};
use rusqlite::Connection;
use serde_json::{json, Value};

pub const GW: usize = motion::GW;
pub const GH: usize = motion::GH;
pub const N: usize = GW * GH;
/// A cell is "moving" in a clip when it moved in at least this much of its frame pairs (0..255; 9 = two pairs of ~59).
pub const ACTIVE_MIN: u8 = 9;
/// Fewer clips than this say nothing about a share.
pub const MIN_CLIPS: usize = 6;
/// Traffic light: up to this share is green, up to the next yellow, up to the next red, above that the zone is unfit.
pub const GREEN_MAX: f64 = 0.15;
pub const YELLOW_MAX: f64 = 0.33;
pub const BAD_MIN: f64 = 0.66;
/// What the package asks Claude to reach.
pub const TARGET: f64 = GREEN_MAX;

/// Connected moving cells that make a clip fire: the calm threshold of a day clip, as a count of cells.
pub fn min_cells() -> usize {
    (blocks::BlockParams::default().calm_day * N as f32).ceil() as usize
}

#[derive(Clone, Debug)]
pub struct ClipMap {
    /// 32x18 u8.
    pub map: Vec<u8>,
}

/// `green` / `yellow` / `red` / `bad` for a share 0..1.
pub fn light(share: f64) -> &'static str {
    if share <= GREEN_MAX {
        "green"
    } else if share <= YELLOW_MAX {
        "yellow"
    } else if share <= BAD_MIN {
        "red"
    } else {
        "bad"
    }
}

pub fn light_text(l: &str) -> &'static str {
    match l {
        "green" => "в норме",
        "yellow" => "много срабатываний",
        "red" => "шумно: сузить зону или это дорога / улица",
        "bad" => "зона не годится",
        _ => "нет данных",
    }
}

// ---------------------------------------------------------------- cells

/// Centre of cell `i` as a share of the frame.
fn centre(i: usize) -> (f64, f64) {
    (((i % GW) as f64 + 0.5) / GW as f64, ((i / GW) as f64 + 0.5) / GH as f64)
}

/// The corners where a time stamp or a logo sit are noise always.
pub fn in_corner(x: f64, y: f64) -> bool {
    let (cw, ch) = (f64::from(shift::CORNER_W), f64::from(shift::CORNER_H));
    (x < cw || x > 1.0 - cw) && (y < ch || y > 1.0 - ch)
}

/// (plausible, noise) polygons of the epoch's zones JSON; "clear" zones and broken ones are ignored.
fn split_zones(zones_json: &str) -> (Vec<Vec<[f64; 2]>>, Vec<Vec<[f64; 2]>>) {
    let (mut plaus, mut noise) = (Vec::new(), Vec::new());
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(zones_json) else { return (plaus, noise) };
    for item in list {
        let Some(pts) = item.get("points").and_then(Value::as_array) else { continue };
        let poly: Vec<[f64; 2]> = pts.iter().filter_map(|p| Some([p.get(0)?.as_f64()?, p.get(1)?.as_f64()?])).collect();
        if poly.len() < 3 {
            continue;
        }
        match item.get("kind").and_then(Value::as_str) {
            Some("plausible") => plaus.push(poly),
            Some("noise") => noise.push(poly),
            _ => {}
        }
    }
    (plaus, noise)
}

/// The cells that count for these zones.
pub fn counted_cells(zones_json: &str) -> Vec<bool> {
    let (plaus, noise) = split_zones(zones_json);
    (0..N)
        .map(|i| {
            let (x, y) = centre(i);
            !in_corner(x, y) && (plaus.is_empty() || plaus.iter().any(|p| motion::point_in(p, x, y))) && !noise.iter().any(|p| motion::point_in(p, x, y))
        })
        .collect()
}

/// The cells that count when the scouting maps themselves are the zones: walk map as the plausible zone, noise map as noise
/// (both 160x90, 255 = set). A cell is walked when more than half of its 5x5 pixels are.
pub fn cells_from_masks(walk: &[u8], noise: &[u8]) -> Vec<bool> {
    let (mw, mh) = (motion::MW, motion::MH);
    if walk.len() != mw * mh || noise.len() != mw * mh {
        return vec![false; N];
    }
    let (kx, ky) = (mw / GW, mh / GH);
    (0..N)
        .map(|i| {
            let (cx, cy) = (i % GW, i / GW);
            let count = |m: &[u8]| (0..ky).flat_map(|dy| (0..kx).map(move |dx| (dx, dy))).filter(|&(dx, dy)| m[(cy * ky + dy) * mw + cx * kx + dx] > 127).count();
            let (x, y) = centre(i);
            !in_corner(x, y) && count(walk) * 2 > kx * ky && count(noise) * 2 <= kx * ky
        })
        .collect()
}

/// Does a clip with this map fire in these cells?
pub fn fires(map: &[u8], counted: &[bool]) -> bool {
    if map.len() != N || counted.len() != N {
        return false;
    }
    let hit: Vec<bool> = (0..N).map(|i| counted[i] && map[i] >= ACTIVE_MIN).collect();
    motion::largest_component(&hit, None) >= min_cells()
}

/// (share, clips that fired); `None` when there are too few clips.
pub fn share(maps: &[ClipMap], counted: &[bool]) -> Option<(f64, usize)> {
    if maps.len() < MIN_CLIPS {
        return None;
    }
    let fired = maps.iter().filter(|m| fires(&m.map, counted)).count();
    Some((fired as f64 / maps.len() as f64, fired))
}

// ---------------------------------------------------------------- the database

/// The maps of the scouted clips of an epoch.
pub fn load_maps(conn: &Connection, epoch_id: i64) -> Vec<ClipMap> {
    let Ok(mut st) = conn.prepare("SELECT map FROM scout_clips WHERE epoch_id=?1 AND state=1 AND map IS NOT NULL ORDER BY ts") else { return Vec::new() };
    let rows = st.query_map([epoch_id], |r| Ok(ClipMap { map: r.get(0)? }));
    match rows {
        Ok(rows) => rows.flatten().filter(|m| m.map.len() == N).collect(),
        Err(_) => Vec::new(),
    }
}

fn zones_of(conn: &Connection, epoch_id: i64) -> String {
    conn.query_row("SELECT zones FROM epochs WHERE id=?1", [epoch_id], |r| r.get(0)).unwrap_or_else(|_| "[]".into())
}

/// What the screens show for a share: `{share, light, text, clips, fired}`; `share` is null when it cannot be told.
pub fn describe(maps: &[ClipMap], counted: &[bool]) -> Value {
    match share(maps, counted) {
        Some((s, fired)) => {
            let l = light(s);
            json!({ "share": (s * 1000.0).round() / 1000.0, "light": l, "text": light_text(l), "clips": maps.len(), "fired": fired })
        }
        None => json!({ "share": null, "light": "none", "text": if maps.is_empty() { "нет данных: запустите этап «Разведка зон»" } else { "мало клипов для оценки" }, "clips": maps.len(), "fired": 0 }),
    }
}

/// The share for an epoch with `zones_json` (the epoch's own zones when `None`).
pub fn summary(conn: &Connection, epoch_id: i64, zones_json: Option<&str>) -> Value {
    let maps = load_maps(conn, epoch_id);
    let zones = zones_json.map(str::to_string).unwrap_or_else(|| zones_of(conn, epoch_id));
    describe(&maps, &counted_cells(&zones))
}

/// The 160x90 masks of the scouting evidence (walk, noise), if there are any.
fn evidence_masks(conn: &Connection, epoch_id: i64) -> Option<(Vec<u8>, Vec<u8>)> {
    conn.query_row("SELECT walk, noise FROM zone_evidence WHERE epoch_id=?1", [epoch_id], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))).ok()
}

/// Everything about the alarms of one epoch for the package and the epoch card:
/// with the current zones, with none, and with the scouting maps used as the zones.
pub fn full(conn: &Connection, epoch_id: i64) -> Value {
    let maps = load_maps(conn, epoch_id);
    let zones = zones_of(conn, epoch_id);
    let has_zones = split_zones(&zones).0.len() + split_zones(&zones).1.len() > 0;
    let now = describe(&maps, &counted_cells(&zones));
    let without = describe(&maps, &counted_cells("[]"));
    let scout = evidence_masks(conn, epoch_id).map(|(w, n)| describe(&maps, &cells_from_masks(&w, &n)));
    json!({ "now": now, "has_zones": has_zones, "without_zones": without, "with_scout_walk": scout, "target": TARGET })
}

/// What the browser needs to count by itself while a zone is dragged: the maps and the numbers of the rule.
pub fn payload(conn: &Connection, epoch_id: i64) -> Value {
    let maps = load_maps(conn, epoch_id);
    let zones = zones_of(conn, epoch_id);
    json!({
        "clips": maps.len(),
        "maps": maps.iter().map(|m| providers::b64(&m.map)).collect::<Vec<_>>(),
        "rule": { "grid": [GW, GH], "active_min": ACTIVE_MIN, "min_cells": min_cells(), "min_clips": MIN_CLIPS, "corner_w": shift::CORNER_W, "corner_h": shift::CORNER_H,
                  "green_max": GREEN_MAX, "yellow_max": YELLOW_MAX, "bad_min": BAD_MIN, "target": TARGET },
        "now": describe(&maps, &counted_cells(&zones)),
        "without_zones": describe(&maps, &counted_cells("[]")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_with(cells: &[(usize, usize)]) -> Vec<u8> {
        let mut m = vec![0u8; N];
        for &(x, y) in cells {
            m[y * GW + x] = 120;
        }
        m
    }

    /// A walker: a 3x3 block of cells with the corner at (x, y).
    fn walker(x: usize, y: usize) -> Vec<u8> {
        map_with(&(0..9).map(|k| (x + k % 3, y + k / 3)).collect::<Vec<_>>())
    }

    fn clips(maps: Vec<Vec<u8>>) -> Vec<ClipMap> {
        maps.into_iter().map(|map| ClipMap { map }).collect()
    }

    const PATH_ZONE: &str = r#"[{"kind":"plausible","points":[[0.0,0.45],[1.0,0.45],[1.0,0.80],[0.0,0.80]]}]"#;

    #[test]
    fn the_calm_threshold_of_the_blocks_is_the_size_of_a_firing_group() {
        assert_eq!(min_cells(), 5, "0.8 % of 576 cells, rounded up");
        let all = counted_cells("[]");
        assert!(fires(&walker(14, 8), &all), "nine connected cells fire");
        assert!(!fires(&map_with(&[(14, 8), (15, 8), (14, 9), (15, 9)]), &all), "four cells are below the threshold");
        assert!(!fires(&map_with(&[(14, 8), (16, 8), (14, 10), (16, 10), (18, 8), (18, 10)]), &all), "separate cells do not add up");
        assert!(!fires(&map_with(&[]), &all) && !fires(&[1, 2, 3], &all));
    }

    #[test]
    fn the_corners_never_count() {
        let all = counted_cells("[]");
        assert!(!all[0] && !all[GW - 1] && !all[N - 1] && !all[N - GW], "the four corner cells are out");
        assert!(all[8 * GW + 16], "the middle counts");
        let share_corner = share(&clips((0..8).map(|_| walker(0, 0)).collect()), &all).unwrap();
        assert_eq!(share_corner.1, 0, "a time stamp in the corner fires nothing: {share_corner:?}");
    }

    #[test]
    fn the_share_follows_the_zones() {
        // eight clips: six with a walker on the path (rows 9..11), two with something swaying in the tree line (rows 3..5)
        let mut maps: Vec<Vec<u8>> = (0..6).map(|i| walker(6 + i * 3, 9)).collect();
        maps.push(walker(14, 3));
        maps.push(walker(20, 3));
        let maps = clips(maps);
        let whole = share(&maps, &counted_cells("[]")).unwrap();
        assert_eq!((whole.1, maps.len()), (8, 8), "no zones: every clip fires");
        let path = share(&maps, &counted_cells(PATH_ZONE)).unwrap();
        assert_eq!(path.1, 6, "only the path counts: the tree line is outside");
        // a noise zone over the path takes it back out
        let both = format!(r#"[{},{{"kind":"noise","points":[[0,0.45],[1,0.45],[1,0.60],[0,0.60]]}}]"#, &PATH_ZONE[1..PATH_ZONE.len() - 1]);
        let narrowed = share(&maps, &counted_cells(&both)).unwrap();
        assert!(narrowed.1 < path.1, "a noise zone over part of the path lowers the share: {narrowed:?} vs {path:?}");
        // the path wider than the walkers' band changes nothing, a path shrunk away from them empties the share
        let away = r#"[{"kind":"plausible","points":[[0.0,0.9],[1.0,0.9],[1.0,0.98],[0.0,0.98]]}]"#;
        assert_eq!(share(&maps, &counted_cells(away)).unwrap().1, 0);
        // "clear" zones and broken ones are ignored
        assert_eq!(counted_cells(r#"[{"kind":"clear","points":[[0,0],[1,0],[1,1]]},{"kind":"noise","points":[[0,0],[1,0]]}]"#), counted_cells("[]"));
    }

    #[test]
    fn few_clips_say_nothing() {
        let maps = clips(vec![walker(10, 9); MIN_CLIPS - 1]);
        assert!(share(&maps, &counted_cells("[]")).is_none());
        assert_eq!(describe(&maps, &counted_cells("[]"))["light"], "none");
        assert_eq!(describe(&[], &counted_cells("[]"))["share"], Value::Null);
    }

    #[test]
    fn the_traffic_light_has_its_four_colours() {
        assert_eq!((light(0.0), light(0.15), light(0.151), light(0.33), light(0.331), light(0.66), light(0.661), light(1.0)), ("green", "green", "yellow", "yellow", "red", "red", "bad", "bad"));
        assert!(light_text("red").contains("сузить") && light_text("bad").contains("не годится"));
    }

    #[test]
    fn the_scouting_maps_can_stand_in_for_zones() {
        let (mw, mh) = (motion::MW, motion::MH);
        let (mut walk, noise) = (vec![0u8; mw * mh], vec![0u8; mw * mh]);
        for y in 45..70 {
            for x in 0..mw {
                walk[y * mw + x] = 255; // a band over the path (cells 9..13)
            }
        }
        let cells = cells_from_masks(&walk, &noise);
        assert!(cells[10 * GW + 16] && !cells[3 * GW + 16], "the band counts, the tree line does not");
        assert!(!cells[10 * GW] || in_corner(0.5 / GW as f64, 10.5 / GH as f64) == false);
        assert_eq!(cells_from_masks(&[1, 2], &[3]), vec![false; N], "masks of a wrong size give nothing");
    }

    #[test]
    fn the_database_gives_the_share_for_any_zones() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE epochs (id INTEGER PRIMARY KEY, zones TEXT NOT NULL DEFAULT '[]');
             CREATE TABLE scout_clips (epoch_id INTEGER, path TEXT, ts INTEGER, state INTEGER, pairs INTEGER, map BLOB, pc BLOB, bb BLOB, at INTEGER);
             CREATE TABLE zone_evidence (epoch_id INTEGER, window TEXT, noise BLOB, walk BLOB, clips_used INTEGER, yolo_points INTEGER, at INTEGER);",
        )
        .unwrap();
        conn.execute("INSERT INTO epochs(id, zones) VALUES (1, ?1)", [PATH_ZONE]).unwrap();
        for i in 0..8 {
            let map = if i < 2 { walker(14, 3) } else { walker(6 + i * 2, 9) };
            conn.execute("INSERT INTO scout_clips(epoch_id,path,ts,state,pairs,map,at) VALUES (1,?1,?2,1,50,?3,0)", rusqlite::params![format!("c{i}.mp4"), i as i64, map]).unwrap();
        }
        conn.execute("INSERT INTO scout_clips(epoch_id,path,ts,state,pairs,at) VALUES (1,'bad.mp4',9,2,0,0)", []).unwrap();
        assert_eq!(load_maps(&conn, 1).len(), 8, "an unreadable clip has no map and does not count");
        let f = full(&conn, 1);
        assert_eq!(f["now"]["fired"], 6, "{f}");
        assert_eq!(f["without_zones"]["fired"], 8);
        assert_eq!(f["has_zones"], true);
        assert!(f["with_scout_walk"].is_null(), "no evidence yet");
        let p = payload(&conn, 1);
        assert_eq!((p["clips"].as_u64(), p["maps"].as_array().map(Vec::len), p["rule"]["min_cells"].as_u64()), (Some(8), Some(8), Some(5)));
        // the draft's zones, not the epoch's, when they are given
        assert_eq!(summary(&conn, 1, Some("[]"))["fired"], 8);
        assert_eq!(summary(&conn, 1, None)["fired"], 6);
        assert_eq!(summary(&conn, 99, None)["light"], "none", "an unknown epoch has no data and no error");
    }
}
