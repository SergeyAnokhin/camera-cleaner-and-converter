//! The person gate: the last thing between a picture and any cloud (Gemini, OpenRouter, Claude Code).
//!
//! The user's rule: frames of any room may be shown to a cloud AI, the nursery included, but only
//! after the detector on THIS PC has looked at the very frame that would leave and found no person.
//! So the gate works on frames, not on clips or epochs, and it fails closed: no weights, a broken
//! model, a frame of the wrong size — the frame stays here.
//!
//! In rooms a person is often small, half covered or lying in bed in infrared light, which YOLO
//! misses more easily; there the frame is looked at six times (whole + five overlapping tiles at
//! full detail). Outdoors one look at the whole frame is enough.
//!
//! The gate is not perfect: a sleeper fully under a blanket is not a "person" to any detector. The
//! screens say so, and an epoch can still be banned from the cloud by its flag.

use crate::config::Config;
use crate::{db, detect, grid, yolo};
use rusqlite::{params, Connection, OptionalExtension};

/// How carefully a frame is searched.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Care {
    /// The whole frame once.
    Whole,
    /// The whole frame and five overlapping tiles: rooms, and places nobody has named yet.
    Tiles,
}

/// Rooms where people live, and epochs without a role, get the careful search.
pub fn care_for(role: &str) -> Care {
    match role {
        "garden" | "coop" | "trap" | "street" | "other" => Care::Whole,
        _ => Care::Tiles,
    }
}

enum Eye {
    Yolo(Box<yolo::Model>),
    #[cfg(test)]
    Fake(fn(&[u8]) -> bool),
    Closed(String),
}

pub struct Gate {
    eye: Eye,
    conf: f32,
    /// Part of the memory key: a verdict of other weights or another threshold does not count.
    id: String,
}

impl Gate {
    /// Loads the detector. Without it every frame is refused, with the reason.
    pub fn open(cfg: &Config) -> Gate {
        let conf = (cfg.ai.person_conf as f32).clamp(0.05, 0.35);
        let threads = (std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) / 2).clamp(1, 4);
        match detect::model_status(cfg).and_then(|id| detect::open_model(cfg, threads).map(|m| (id, m))) {
            Ok((id, m)) => Gate { eye: Eye::Yolo(Box::new(m)), conf, id: format!("{id}|{conf:.2}") },
            Err(e) => Gate { eye: Eye::Closed(e), conf, id: String::new() },
        }
    }

    /// A gate that lets nothing through and loads nothing.
    pub fn none() -> Gate {
        Gate { eye: Eye::Closed("не загружен".into()), conf: 1.0, id: String::new() }
    }

    #[cfg(test)]
    pub fn fake(person: fn(&[u8]) -> bool) -> Gate {
        Gate { eye: Eye::Fake(person), conf: 0.15, id: "fake".into() }
    }

    #[cfg(test)]
    pub fn closed() -> Gate {
        Gate { eye: Eye::Closed("нет весов".into()), conf: 0.15, id: String::new() }
    }

    /// Why nothing can be let through at all.
    pub fn closed_why(&self) -> Option<String> {
        match &self.eye {
            Eye::Closed(e) => Some(format!("проверка на людей недоступна ({e}), поэтому ни один кадр не покинет этот ПК. Нужны веса детектора: Настройки → ИИ")),
            _ => None,
        }
    }

    /// Is somebody in this frame (RGB 1280x720)? An error means "treat as yes".
    pub fn person(&mut self, frame: &[u8], care: Care) -> Result<bool, String> {
        if frame.len() != grid::SW * grid::SH * 3 {
            return Err("кадр не 1280x720".into());
        }
        let conf = self.conf;
        match &mut self.eye {
            Eye::Closed(e) => Err(e.clone()),
            #[cfg(test)]
            Eye::Fake(f) => Ok(f(frame)),
            Eye::Yolo(m) => {
                let whole = (0, 0, grid::SW, grid::SH);
                let (hw, hh) = (grid::SW / 2, grid::SH / 2);
                let mut rects = vec![whole];
                if care == Care::Tiles {
                    rects.extend([(0, 0, hw, hh), (hw, 0, hw, hh), (0, hh, hw, hh), (hw, hh, hw, hh), (hw / 2, hh / 2, hw, hh)]);
                }
                for r in rects {
                    let small = grid::resize_area(frame, grid::SW, r, yolo::FW, yolo::FH);
                    if m.detect(&small, conf)?.iter().any(|d| d.cls == "person") {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    /// The same question with a memory: a frame that was looked at once is not looked at again.
    /// Anything but a clear "nobody" is `Err(why)`.
    pub fn check(&mut self, conn: &Connection, key: &str, frame: &[u8], care: Care) -> Result<(), String> {
        const SEEN: &str = "на кадре может быть человек: остаётся на этом ПК";
        let key = self.key(key, care);
        if let Some(p) = known(conn, &key) {
            return if p { Err(SEEN.into()) } else { Ok(()) };
        }
        let person = self.person(frame, care)?;
        let _ = conn.execute("INSERT OR REPLACE INTO person_checks(key,person,at) VALUES(?1,?2,?3)", params![key, person as i64, db::now()]);
        if person {
            Err(SEEN.into())
        } else {
            Ok(())
        }
    }

    fn key(&self, key: &str, care: Care) -> String {
        db::fnv_hex(&[self.id.as_bytes(), format!("{care:?}").as_bytes(), key.as_bytes()])
    }

    /// What is already known about a frame, without looking.
    #[cfg(test)]
    pub fn remembers(&self, conn: &Connection, key: &str, care: Care) -> Option<bool> {
        known(conn, &self.key(key, care))
    }
}

fn known(conn: &Connection, key: &str) -> Option<bool> {
    conn.query_row("SELECT person FROM person_checks WHERE key=?1", [key], |r| r.get::<_, i64>(0)).optional().ok().flatten().map(|p| p == 1)
}

/// Memory key of a frame of a clip.
pub fn frame_key(camera_id: i64, path: &str, t: f64) -> String {
    format!("{camera_id}|{path}|{t:.1}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE person_checks(key TEXT PRIMARY KEY, person INTEGER NOT NULL, at INTEGER NOT NULL)").unwrap();
        c
    }

    #[test]
    fn without_a_detector_nothing_passes() {
        let mut g = Gate::closed();
        let f = vec![0u8; grid::SW * grid::SH * 3];
        assert!(g.check(&db(), "a", &f, Care::Whole).is_err());
        assert!(g.closed_why().unwrap().contains("ни один кадр"));
        // a config without weights gives the same closed gate, not a panic
        let mut cfg = Config::default();
        cfg.detect.model = "/nowhere/none.onnx".into();
        assert!(Gate::open(&cfg).closed_why().is_some());
    }

    #[test]
    fn a_person_is_remembered_and_a_frame_of_a_wrong_size_is_refused() {
        let c = db();
        let mut g = Gate::fake(|f| f[0] == 255);
        let mut f = vec![0u8; grid::SW * grid::SH * 3];
        assert!(g.check(&c, "empty", &f, Care::Whole).is_ok());
        f[0] = 255;
        assert!(g.check(&c, "mum", &f, Care::Whole).is_err());
        assert_eq!(g.remembers(&c, "mum", Care::Whole), Some(true));
        assert_eq!(g.remembers(&c, "mum", Care::Tiles), None, "a careful look is another question");
        f[0] = 0;
        assert!(g.check(&c, "mum", &f, Care::Whole).is_err(), "the first look counts");
        assert!(g.check(&c, "short", &[0u8; 10], Care::Whole).is_err());
    }

    #[test]
    fn rooms_and_unnamed_places_are_searched_carefully() {
        for r in ["nursery", "room", "test", "blocked", ""] {
            assert_eq!(care_for(r), Care::Tiles, "{r}");
        }
        assert_eq!(care_for("garden"), Care::Whole);
    }
}
