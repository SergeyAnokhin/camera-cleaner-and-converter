//! Repair of one camera quirk: an mp4 whose second (small) video track is empty.
//!
//! The camera writes a track header with a chunk table entry but no chunks, and ffmpeg refuses the
//! whole file ("contradictionary STSC and STCO ... Invalid data found when processing input") though
//! the main video and the audio are intact. The fix is one number in the header: the entry count of
//! the empty track's `stsc` becomes 0. The original on the share is never touched: the repaired
//! copy lives in the temp folder for the time of one analysis and is deleted right after.

use crate::motion::AnErr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Files bigger than this are not copied (a clip is 2-12 MB; a huge one is something else).
const MAX_COPY: u64 = 256 * 1024 * 1024;
const PREFIX: &str = "camclean-fix-";

/// Does this ffmpeg message mean "could not read the header"? (Only then is a repair worth trying.)
pub fn is_header_fault(msg: &str) -> bool {
    msg.contains("Invalid data found") || msg.contains("contradictionary STSC") || msg.contains("error reading header")
}

fn be32(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// (type, start, size) of the boxes in `b[from..to]`; a broken size ends the walk.
fn boxes(b: &[u8], from: usize, to: usize) -> Vec<(String, usize, usize)> {
    let (mut out, mut at) = (Vec::new(), from);
    while at + 8 <= to {
        let Some(mut size) = be32(b, at) else { break };
        let kind = String::from_utf8_lossy(&b[at + 4..at + 8]).into_owned();
        if size == 1 {
            // 64-bit size: only a top-level `mdat` is ever this big; walk past it
            let Some(big) = b.get(at + 8..at + 16).and_then(|x| <[u8; 8]>::try_from(x).ok()) else { break };
            size = u64::from_be_bytes(big) as usize;
        } else if size == 0 {
            size = to - at;
        }
        if size < 8 || at + size > to {
            break;
        }
        out.push((kind, at, size));
        at += size;
    }
    out
}

/// The boxes inside `parent`.
fn inside(b: &[u8], parent: &(String, usize, usize)) -> Vec<(String, usize, usize)> {
    boxes(b, parent.1 + 8, parent.1 + parent.2)
}

/// Sets the `stsc` entry count to 0 in every track that has no chunks (`stco`/`co64` with 0 entries) but
/// claims some in `stsc`. Returns how many tracks were changed.
pub fn patch_empty_tracks(b: &mut [u8]) -> usize {
    let mut fixes = Vec::new();
    for moov in boxes(b, 0, b.len()).iter().filter(|x| x.0 == "moov") {
        for trak in inside(b, moov).iter().filter(|x| x.0 == "trak") {
            for mdia in inside(b, trak).iter().filter(|x| x.0 == "mdia") {
                for minf in inside(b, mdia).iter().filter(|x| x.0 == "minf") {
                    for stbl in inside(b, minf).iter().filter(|x| x.0 == "stbl") {
                        let tbl = inside(b, stbl);
                        let chunks = tbl.iter().find(|x| x.0 == "stco" || x.0 == "co64");
                        let stsc = tbl.iter().find(|x| x.0 == "stsc");
                        if let (Some(co), Some(sc)) = (chunks, stsc) {
                            // full box: 8 header + 1 version + 3 flags, then the entry count
                            if be32(b, co.1 + 12) == Some(0) && be32(b, sc.1 + 12).is_some_and(|n| n > 0) {
                                fixes.push(sc.1 + 12);
                            }
                        }
                    }
                }
            }
        }
    }
    for at in &fixes {
        b[*at..*at + 4].copy_from_slice(&[0, 0, 0, 0]);
    }
    fixes.len()
}

/// A repaired copy of a clip in the temp folder; deleted when dropped.
pub struct Fixed(PathBuf);

impl Fixed {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Fixed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Copies leftovers of a crashed run away once per process (copies older than 6 hours).
fn sweep_old(dir: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 6 * 3600);
            if name.starts_with(PREFIX) && old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    });
}

/// Reads the clip, repairs the header in memory and writes the copy. `None` when the file is not of this
/// kind (nothing to repair), too big or unreadable.
pub fn fixed_copy(clip: &Path) -> Option<Fixed> {
    static N: AtomicU64 = AtomicU64::new(0);
    if std::fs::metadata(clip).ok()?.len() > MAX_COPY {
        return None;
    }
    let mut data = std::fs::read(clip).ok()?;
    if patch_empty_tracks(&mut data) == 0 {
        return None;
    }
    let dir = std::env::temp_dir();
    sweep_old(&dir);
    let to = dir.join(format!("{PREFIX}{}-{}.mp4", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    std::fs::write(&to, &data).ok()?;
    Some(Fixed(to))
}

/// Runs `f` on the clip; when ffmpeg cannot read the header, runs it once more on a repaired copy.
/// The original error is returned when the copy does not help either.
pub fn with_repair<T>(clip: &Path, f: impl Fn(&Path) -> Result<T, AnErr>) -> Result<T, AnErr> {
    let first = f(clip);
    let Err(AnErr::Failed(msg)) = &first else { return first };
    if !is_header_fault(msg) {
        return first;
    }
    let Some(copy) = fixed_copy(clip) else { return first };
    match f(copy.path()) {
        Ok(v) => Ok(v),
        Err(AnErr::Cancelled) => Err(AnErr::Cancelled),
        Err(_) => first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &str, body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind.as_bytes());
        v.extend_from_slice(body);
        v
    }

    /// A full box with an entry count and nothing else.
    fn table(kind: &str, entries: u32) -> Vec<u8> {
        let mut body = vec![0, 0, 0, 0];
        body.extend_from_slice(&entries.to_be_bytes());
        if entries > 0 && kind == "stsc" {
            body.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
        }
        bx(kind, &body)
    }

    fn trak(stsc: u32, stco: u32) -> Vec<u8> {
        let stbl = [table("stsc", stsc), table("stco", stco)].concat();
        bx("trak", &bx("mdia", &bx("minf", &bx("stbl", &stbl))))
    }

    fn file(traks: &[Vec<u8>]) -> Vec<u8> {
        [bx("ftyp", b"isom0000"), bx("mdat", &[7u8; 64]), bx("moov", &traks.concat())].concat()
    }

    fn stsc_count(b: &[u8], nth: usize) -> usize {
        let mut seen = 0;
        for at in 0..b.len().saturating_sub(4) {
            if &b[at..at + 4] == b"stsc" {
                if seen == nth {
                    return be32(b, at + 8).unwrap();
                }
                seen += 1;
            }
        }
        panic!("no stsc")
    }

    #[test]
    fn an_empty_track_loses_its_chunk_claim_and_the_good_track_is_untouched() {
        let mut f = file(&[trak(1, 289), trak(1, 0), trak(1, 24)]);
        assert_eq!(patch_empty_tracks(&mut f), 1);
        assert_eq!(stsc_count(&f, 0), 1, "main video");
        assert_eq!(stsc_count(&f, 1), 0, "the empty track");
        assert_eq!(stsc_count(&f, 2), 1, "audio");
        assert_eq!(patch_empty_tracks(&mut f), 0, "a second pass finds nothing");
    }

    #[test]
    fn a_healthy_file_and_garbage_are_left_alone() {
        let mut ok = file(&[trak(1, 10), trak(1, 5)]);
        let copy = ok.clone();
        assert_eq!(patch_empty_tracks(&mut ok), 0);
        assert_eq!(ok, copy);
        let mut junk = vec![0xffu8; 200];
        assert_eq!(patch_empty_tracks(&mut junk), 0);
        let mut cut = file(&[trak(1, 0)]);
        cut.truncate(cut.len() - 9);
        assert_eq!(patch_empty_tracks(&mut cut), 0, "a cut header is not guessed at");
        assert_eq!(patch_empty_tracks(&mut []), 0);
    }

    /// By hand: `CAMCLEAN_BAD_CLIP=<path of a clip ffmpeg rejects> cargo test real_clip -- --ignored`.
    #[test]
    #[ignore]
    fn real_clip_opens_after_the_repair() {
        let clip = PathBuf::from(std::env::var("CAMCLEAN_BAD_CLIP").expect("CAMCLEAN_BAD_CLIP"));
        let ffmpeg = std::env::var("CAMCLEAN_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        let read = |p: &Path| -> Result<usize, AnErr> {
            let out = std::process::Command::new(&ffmpeg)
                .args(["-nostdin", "-v", "error", "-i"]).arg(p).args(["-an", "-vf", "fps=1,scale=320:180", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
                .output().map_err(|e| AnErr::Failed(e.to_string()))?;
            if out.stdout.is_empty() { Err(AnErr::Failed(String::from_utf8_lossy(&out.stderr).into_owned())) } else { Ok(out.stdout.len() / (320 * 180 * 3)) }
        };
        assert!(read(&clip).is_err(), "the original is rejected");
        let Ok(frames) = with_repair(&clip, read) else { panic!("the repaired copy is not read") };
        assert!(frames >= 2, "frames: {frames}");
        println!("frames read from the repaired copy: {frames}");
    }

    #[test]
    fn only_header_faults_are_worth_a_repair() {
        assert!(is_header_fault("Error opening input files: Invalid data found when processing input"));
        assert!(!is_header_fault("ffmpeg завис (шара не отвечает?), остановлен через 180 с"));
        assert!(!is_header_fault("ffmpeg не вернул кадров"));
    }

    #[test]
    fn the_copy_is_made_once_used_and_deleted() {
        let dir = std::env::temp_dir().join(format!("camclean-mp4fix-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.mp4");
        std::fs::write(&bad, file(&[trak(1, 289), trak(1, 0)])).unwrap();
        let healthy = dir.join("good.mp4");
        std::fs::write(&healthy, file(&[trak(1, 289)])).unwrap();

        let tried = std::sync::Mutex::new(Vec::<PathBuf>::new());
        let f = |p: &Path| -> Result<usize, AnErr> {
            tried.lock().unwrap().push(p.to_path_buf());
            if p == bad.as_path() {
                Err(AnErr::Failed("Error opening input files: Invalid data found when processing input".into()))
            } else {
                Ok(std::fs::read(p).unwrap().len())
            }
        };
        assert!(with_repair(&bad, f).is_ok(), "the second try is on the repaired copy");
        let used = tried.lock().unwrap().clone();
        assert_eq!(used.len(), 2);
        assert!(!used[1].exists(), "the copy is deleted after use");
        assert!(bad.exists(), "the original stays");

        // a file ffmpeg rejects that is not of this kind: one try, the original message comes back
        tried.lock().unwrap().clear();
        let g = |p: &Path| -> Result<(), AnErr> {
            tried.lock().unwrap().push(p.to_path_buf());
            Err(AnErr::Failed("Invalid data found when processing input".into()))
        };
        assert!(matches!(with_repair(&healthy, g), Err(AnErr::Failed(m)) if m.contains("Invalid data")));
        assert_eq!(tried.lock().unwrap().len(), 1, "nothing to repair: no second try");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
