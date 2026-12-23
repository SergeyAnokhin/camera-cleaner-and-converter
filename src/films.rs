//! Time-lapse films: what is left of months in which nothing happened.
//!
//! Two kinds: `days` — one frame per day, the life of a place over seasons, made from the pictures the
//! "Кадры" stage has already taken (a draft in seconds) or read again from the clips in 720p; `clips` —
//! one frame per clip of a junk block, so that a deleted week can still be watched in a minute.
//!
//! Frames go through this process as raw RGB: the date is painted on them and the brightness of
//! neighbouring frames is evened out, then one ffmpeg makes an H.264 file any browser and phone plays.
//! Films are written to `[storage] films` on this PC, never to the share.

use crate::config::Config;
use crate::draw::Canvas;
use crate::motion::AnErr;
use crate::packs::spread;
use crate::stage::StageJob;
use crate::{db, epochs, escalate, grid, profiles, timeparse};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

/// Most frames of one film: a minute at 25 fps.
const MAX_FRAMES: usize = 1500;

pub fn dir(cfg: &Config) -> PathBuf {
    PathBuf::from(&cfg.storage.films)
}

#[cfg(windows)]
fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000);
}
#[cfg(not(windows))]
fn hide_window(_cmd: &mut Command) {}

/// Keeps the brightness from jumping between frames: each frame is pulled toward a running mean.
struct Even {
    mean: f32,
}

impl Even {
    fn apply(&mut self, px: &mut [u8]) {
        let n = (px.len() / 7).max(1);
        let m = (px.iter().step_by(7).map(|v| *v as u64).sum::<u64>() as f32 / n as f32).max(1.0);
        if self.mean <= 0.0 || (m / self.mean) > 2.2 || (self.mean / m) > 2.2 {
            // Another place or day turned to night: start again, do not fade.
            self.mean = m;
            return;
        }
        self.mean = self.mean * 0.8 + m * 0.2;
        let gain = ((self.mean / m).clamp(0.75, 1.35) * 256.0) as u32;
        for v in px.iter_mut() {
            *v = ((*v as u32 * gain) >> 8).min(255) as u8;
        }
    }
}

struct Encoder {
    child: Child,
    pipe: Option<ChildStdin>,
    w: usize,
    h: usize,
    even: Even,
    frames: usize,
}

impl Encoder {
    fn start(ffmpeg: &str, out: &Path, w: usize, h: usize, fps: u32) -> Result<Encoder, String> {
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-nostdin", "-nostats", "-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{w}x{h}"), "-r", &fps.to_string(), "-i", "pipe:0"]);
        cmd.args(["-an", "-c:v", "libx264", "-preset", "fast", "-crf", "23", "-pix_fmt", "yuv420p", "-movflags", "+faststart", "-y"]).arg(out);
        cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        hide_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("ffmpeg не запускается: {e}"))?;
        let pipe = child.stdin.take();
        Ok(Encoder { child, pipe, w, h, even: Even { mean: 0.0 }, frames: 0 })
    }

    fn push(&mut self, mut px: Vec<u8>, stamp: &str) -> Result<(), String> {
        if px.len() != self.w * self.h * 3 {
            return Ok(());
        }
        self.even.apply(&mut px);
        let s = (self.h / 180).max(2);
        Canvas { px: &mut px, w: self.w, h: self.h }.label(s * 3, self.h - s * 12, s, stamp, [255, 255, 255]);
        self.pipe.as_mut().ok_or("ffmpeg закрыт")?.write_all(&px).map_err(|e| format!("ffmpeg не принял кадр: {e}"))?;
        self.frames += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<usize, String> {
        drop(self.pipe.take());
        let ok = self.child.wait().map_err(|e| e.to_string())?.success();
        if ok && self.frames > 0 {
            Ok(self.frames)
        } else {
            Err("ffmpeg не собрал фильм (есть ли в нём libx264?)".into())
        }
    }

    fn abort(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Shot {
    day: i64,
    path: String,
    t: f64,
    stamp: String,
}

/// Reads the shots in parallel and hands them over in order. Unreadable ones are skipped.
fn shoot(job: &StageJob, cfg: &Config, camera: &str, shots: &[Shot], enc: &mut Encoder) -> Result<(), AnErr> {
    let root = PathBuf::from(&cfg.archive.root);
    let workers = cfg.resources.workers.clamp(1, 8);
    let next = AtomicUsize::new(0);
    type Slot = Option<Result<Vec<u8>, ()>>;
    // (first shot not handed over yet, frames waiting for their turn)
    let state: Mutex<(usize, Vec<Slot>)> = Mutex::new((0, shots.iter().map(|_| None).collect()));
    let bell = Condvar::new();
    let mut result = Ok(());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= shots.len() {
                    return;
                }
                // A frame is 2.7 MB: never far ahead of the encoder.
                {
                    let mut g = state.lock().unwrap();
                    while i > g.0 + workers * 3 && !job.cancelled() {
                        g = bell.wait_timeout(g, std::time::Duration::from_millis(300)).unwrap().0;
                    }
                }
                let r = if job.cancelled() { Err(()) } else { escalate::grab_with_share_wait(job, &root, &cfg.tools.ffmpeg, &root.join(camera).join(&shots[i].path), shots[i].t).map_err(|_| ()) };
                state.lock().unwrap().1[i] = Some(r);
                bell.notify_all();
            });
        }
        for (i, shot) in shots.iter().enumerate() {
            let r = {
                let mut g = state.lock().unwrap();
                while g.1[i].is_none() {
                    g = bell.wait_timeout(g, std::time::Duration::from_millis(300)).unwrap().0;
                }
                g.0 = i + 1;
                g.1[i].take().unwrap()
            };
            bell.notify_all();
            if job.cancelled() {
                result = Err(AnErr::Cancelled);
                continue; // the workers still have to be waited for
            }
            if result.is_ok() {
                job.tick(0, r.is_ok(), None);
                if let Ok(px) = r {
                    if let Err(e) = enc.push(px, &shot.stamp) {
                        job.stop();
                        result = Err(AnErr::Failed(e));
                    }
                }
            }
        }
    });
    result
}

/// The pictures of the "Кадры" stage (480 px wide), decoded by one ffmpeg.
fn from_cache(job: &StageJob, cfg: &Config, files: Vec<(PathBuf, String, i64)>, enc: &mut Encoder) -> Result<(), AnErr> {
    let (w, h) = (enc.w, enc.h);
    let mut cmd = Command::new(&cfg.tools.ffmpeg);
    cmd.args(["-nostdin", "-nostats", "-v", "error", "-f", "image2pipe", "-c:v", "mjpeg", "-i", "pipe:0", "-vf", &format!("scale={w}:{h}"), "-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"]);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| AnErr::Failed(format!("ffmpeg не запускается: {e}")))?;
    let (mut sin, mut out) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
    let stamps: Vec<String> = files.iter().map(|f| f.1.clone()).collect();
    std::thread::spawn(move || {
        for (p, ..) in files {
            if let Ok(b) = std::fs::read(p) {
                if sin.write_all(&b).is_err() {
                    return;
                }
            }
        }
    });
    let mut r = Ok(());
    for s in stamps {
        let mut px = vec![0u8; w * h * 3];
        if job.cancelled() {
            r = Err(AnErr::Cancelled);
            break;
        }
        if out.read_exact(&mut px).is_err() {
            break;
        }
        job.tick(0, true, None);
        if let Err(e) = enc.push(px, &s) {
            r = Err(AnErr::Failed(e));
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    r
}

/// What to film.
pub enum What {
    /// One frame per day of the camera. `hd` reads the clips again in 720p, otherwise the ready 480 px pictures.
    Days { hd: bool },
    /// One frame per clip of a junk block.
    Block(i64),
}

/// Makes a film; returns its row, or `None` when the user stopped it.
pub fn make(job: &StageJob, cfg: &Config, conn: &Connection, camera_id: i64, what: What) -> Result<Option<Value>, String> {
    let e2s = |e: rusqlite::Error| e.to_string();
    let camera: String = conn.query_row("SELECT name FROM cameras WHERE id=?1", [camera_id], |r| r.get(0)).map_err(|_| "камера не найдена".to_string())?;
    let t = Instant::now();
    let (mut shots, mut cached) = (Vec::new(), Vec::new());
    let (kind, block, title) = match &what {
        What::Days { hd } => {
            let mut days: Vec<(i64, String, bool)> = conn
                .prepare("SELECT day, clip, bright, sat FROM epoch_days WHERE camera_id=?1 AND state=1 AND clip IS NOT NULL ORDER BY day")
                .and_then(|mut s| {
                    s.query_map([camera_id], |r| {
                        let (b, s): (f64, f64) = (r.get::<_, Option<f64>>(2)?.unwrap_or(0.0), r.get::<_, Option<f64>>(3)?.unwrap_or(0.0));
                        Ok((r.get(0)?, r.get(1)?, s >= profiles::IR_SAT as f64 && b >= profiles::DARK_BRIGHT as f64))
                    })?
                    .collect()
                })
                .map_err(e2s)?;
            // Night pictures between daylight ones only make the film flicker.
            if days.iter().filter(|d| d.2).count() * 2 >= days.len() {
                days.retain(|d| d.2);
            }
            let pick = spread(days.len(), MAX_FRAMES);
            for i in pick {
                let d = &days[i];
                let stamp = timeparse::day_iso(d.0);
                if *hd {
                    shots.push(Shot { day: d.0, path: d.1.clone(), t: 1.0, stamp });
                } else {
                    let p = epochs::frame_path(cfg, camera_id, d.0);
                    if p.exists() {
                        cached.push((p, stamp, d.0));
                    }
                }
            }
            ("days", None, "Жизнь места: один кадр в день".to_string())
        }
        What::Block(id) => {
            let clips: Vec<(String, i64, f64)> = conn
                .prepare("SELECT bc.path, bc.ts, m.peak FROM block_clips bc LEFT JOIN motion m ON m.camera_id=bc.camera_id AND m.path=bc.path AND m.state=1 WHERE bc.block_id=?1 AND bc.camera_id=?2 ORDER BY bc.ts")
                .and_then(|mut s| s.query_map(params![id, camera_id], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<f64>>(2)?.unwrap_or(1.0))))?.collect())
                .map_err(e2s)?;
            for i in spread(clips.len(), MAX_FRAMES) {
                let c = &clips[i];
                let m = c.1.rem_euclid(86400) / 60;
                shots.push(Shot { day: c.1.div_euclid(86400), path: c.0.clone(), t: c.2, stamp: format!("{} {:02}:{:02}", timeparse::day_iso(c.1.div_euclid(86400)), m / 60, m % 60) });
            }
            ("clips", Some(*id), format!("Блок {id}: по кадру из клипа"))
        }
    };
    let n = shots.len() + cached.len();
    if n < 5 {
        return Err("для фильма мало кадров".into());
    }
    let (w, h) = if cached.is_empty() { (grid::SW, grid::SH) } else { (640, 360) };
    // Short stories run slower: at least ten seconds where the frames allow it.
    let fps = (n as u32 / 10).clamp(6, 24);
    job.add_todo(n as u64);
    std::fs::create_dir_all(dir(cfg)).map_err(|e| format!("папка фильмов: {e}"))?;
    let slug: String = camera.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let file = format!("{slug}-{kind}-{}.mp4", db::now());
    let tmp = dir(cfg).join(format!("{file}.tmp.mp4"));
    let mut enc = Encoder::start(&cfg.tools.ffmpeg, &tmp, w, h, fps)?;
    let (d0, d1) = if cached.is_empty() { (shots[0].day, shots[n - 1].day) } else { (cached[0].2, cached[n - 1].2) };
    let (t0, t1) = (d0 * 86400, d1 * 86400);
    let r = if cached.is_empty() { shoot(job, cfg, &camera, &shots, &mut enc) } else { from_cache(job, cfg, cached, &mut enc) };
    if let Err(e) = r {
        enc.abort();
        let _ = std::fs::remove_file(&tmp);
        return match e {
            AnErr::Cancelled => Ok(None),
            AnErr::Failed(m) => Err(m),
        };
    }
    let frames = match enc.finish() {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    std::fs::rename(&tmp, dir(cfg).join(&file)).map_err(|e| format!("папка фильмов: {e}"))?;
    let bytes = std::fs::metadata(dir(cfg).join(&file)).map(|m| m.len()).unwrap_or(0);
    let secs = t.elapsed().as_secs_f64();
    conn.execute(
        "INSERT INTO films(camera_id,kind,title,file,t0,t1,frames,fps,bytes,secs,block_id,created) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![camera_id, kind, title, file, t0, t1, frames as i64, fps, bytes as i64, secs, block, db::now()],
    )
    .map_err(e2s)?;
    let id = conn.last_insert_rowid();
    Ok(list(conn, Some(camera_id)).map_err(e2s)?.into_iter().find(|f| f["id"] == id))
}

pub fn list(conn: &Connection, camera_id: Option<i64>) -> rusqlite::Result<Vec<Value>> {
    let mut st = conn.prepare(
        "SELECT f.id, f.camera_id, c.name, f.kind, f.title, f.file, f.t0, f.t1, f.frames, f.fps, f.bytes, f.secs, f.block_id, f.created
         FROM films f JOIN cameras c ON c.id=f.camera_id WHERE (?1 IS NULL OR f.camera_id=?1) ORDER BY f.created DESC LIMIT 300",
    )?;
    let v = st
        .query_map([camera_id], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "camera_id": r.get::<_, i64>(1)?, "camera": r.get::<_, String>(2)?, "kind": r.get::<_, String>(3)?, "title": r.get::<_, String>(4)?, "file": r.get::<_, String>(5)?,
                "t0": r.get::<_, i64>(6)?, "t1": r.get::<_, i64>(7)?, "frames": r.get::<_, i64>(8)?, "fps": r.get::<_, i64>(9)?, "bytes": r.get::<_, i64>(10)?, "secs": r.get::<_, f64>(11)?, "block_id": r.get::<_, Option<i64>>(12)?, "created": r.get::<_, i64>(13)? }))
        })?
        .collect();
    v
}

/// The file of a film (its name comes from our own table and must be a plain name).
pub fn path_of(conn: &Connection, cfg: &Config, id: i64) -> Option<PathBuf> {
    let f: String = conn.query_row("SELECT file FROM films WHERE id=?1", [id], |r| r.get(0)).ok()?;
    (!f.contains(['/', '\\', ':']) && f.ends_with(".mp4")).then(|| dir(cfg).join(f))
}

pub fn delete(conn: &Connection, cfg: &Config, id: i64) -> Result<(), String> {
    let p = path_of(conn, cfg, id).ok_or("фильм не найден")?;
    let _ = std::fs::remove_file(p);
    conn.execute("DELETE FROM films WHERE id=?1", [id]).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brightness_is_evened_but_a_new_scene_starts_afresh() {
        let mut e = Even { mean: 0.0 };
        let mut a = vec![100u8; 700];
        e.apply(&mut a);
        assert_eq!(a[0], 100);
        let mut b = vec![120u8; 700];
        e.apply(&mut b);
        assert!((100..112).contains(&b[0]), "{}", b[0]);
        let mut night = vec![20u8; 700];
        e.apply(&mut night);
        assert_eq!((night[0], e.mean), (20, 20.0));
    }

    #[test]
    fn a_draft_is_made_from_the_day_pictures() {
        let root = std::env::temp_dir().join(format!("camclean-film-{}", std::process::id()));
        let mut cfg = Config::default();
        cfg.storage.cache = root.join("cache").display().to_string();
        cfg.storage.films = root.join("films").display().to_string();
        let conn = db::open_memory();
        conn.execute("INSERT INTO cameras(id,name) VALUES(1,'cam a')", []).unwrap();
        let Ok(jpg) = grid::encode_jpeg("ffmpeg", &vec![90u8; 480 * 270 * 3], 480, 270) else { return eprintln!("ffmpeg not installed: skipped") };
        for d in 100..112 {
            let p = epochs::frame_path(&cfg, 1, d);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, &jpg).unwrap();
            conn.execute("INSERT INTO epoch_days(camera_id,day,clip,state,bright,sat,at) VALUES(1,?1,'x.mp4',1,90,20,0)", [d]).unwrap();
        }
        let job = StageJob::default();
        let f = make(&job, &cfg, &conn, 1, What::Days { hd: false }).unwrap().unwrap();
        assert_eq!((f["frames"].as_i64(), f["t1"].as_i64()), (Some(12), Some(111 * 86400)), "{f}");
        let p = path_of(&conn, &cfg, f["id"].as_i64().unwrap()).unwrap();
        assert!(p.exists() && f["bytes"].as_i64().unwrap() > 500);
        delete(&conn, &cfg, f["id"].as_i64().unwrap()).unwrap();
        assert!(!p.exists() && list(&conn, None).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
