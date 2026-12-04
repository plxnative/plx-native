//! **A caption line in an arbitrary face**, for the subtitle style page's preview of the
//! viewer's subtitle font (Settings > Audio & Subtitles > Subtitle style).
//!
//! The application's own text renderer draws only its bundled UI faces (SDL2_ttf over Inter and the
//! script fallbacks), while a text subtitle is drawn by libass in whichever face the viewer picked
//! (Atkinson Hyperlegible, Open Sans, Arimo, the television's LG Display). The subtitle style preview
//! must show the picked face, so it shapes and rasterizes its lines through the same bundled text
//! facade `rtl.rs` binds for Arabic and Hebrew (HarfBuzz and FreeType in `libass-plx`, which open any
//! face file at a pixel size), and uploads each line as a premultiplied WHITE texture the caller
//! tints: once in the outline ink at the outline's offsets, once in the caption ink.
//!
//! The facade draws ONE face with no fallback, so a line holding a letter the face does not map (the
//! Cyrillic sample under a Latin-only face) is refused here by the face's own cmap
//! (`plx_base::fontcov`), and the caller draws Inter, where libass would have fallen back per letter.
//!
//! Main thread only (it uploads textures). Lines are cached by (file, size, text) and faces by
//! (file, size), both bounded, so a preview that redraws without changing costs no shaping and no
//! file access; the oldest line texture is deleted and the oldest face closed past their bounds.

use std::cell::RefCell;
use std::os::raw::c_uint;
use std::path::{Path, PathBuf};

/// One rendered line: its texture (premultiplied white coverage), its box and where its baseline sits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptionRun {
    pub tex: c_uint,
    pub w: i32,
    pub h: i32,
    /// Rows from the box's top down to the baseline.
    pub ascent: i32,
}

type Key = (PathBuf, i32, String);

/// How many rendered lines stay resident: a two-line sample, while the size changes, plus slack.
const CACHE_LINES: usize = 8;
/// How many opened (file, size) faces stay resident: the sizes a run of Up/Down presses passes through.
const KEPT_FACES: usize = 4;

thread_local! {
    static LINES: RefCell<Vec<(Key, CaptionRun)>> = const { RefCell::new(Vec::new()) };
    static FACES: RefCell<Vec<((PathBuf, i32), super::rtl::Face)>> = const { RefCell::new(Vec::new()) };
    /// Each face file's cmap, read once (`None`: the file is missing or not a font).
    static COVERAGE: RefCell<Vec<(PathBuf, Option<plx_base::fontcov::Coverage>)>> = const { RefCell::new(Vec::new()) };
}

/// Does the face file `path` map every letter of `text`? Read once per file; a missing file maps nothing.
fn covers(path: &Path, text: &str) -> bool {
    COVERAGE.with(|all| {
        let mut all = all.borrow_mut();
        let at = match all.iter().position(|(p, _)| p == path) {
            Some(at) => at,
            None => {
                all.push((path.to_path_buf(), plx_base::fontcov::of_file(path).ok()));
                all.len() - 1
            }
        };
        all[at].1.as_ref().is_some_and(|cov| text.chars().all(|c| c.is_whitespace() || cov.contains(c as u32)))
    })
}

/// Shape and rasterize `text` in `path` at `px`: the coverage box, before any upload. The face is opened
/// once per (file, size) and the oldest closed past [`KEPT_FACES`].
fn shape(path: &Path, px: i32, text: &str) -> Option<super::rtl::Shaped> {
    let shaped = FACES.with(|faces| {
        let mut faces = faces.borrow_mut();
        let at = match faces.iter().position(|((f, s), _)| f == path && *s == px) {
            Some(at) => at,
            None => {
                faces.push(((path.to_path_buf(), px), super::rtl::Face::open(path, px)?));
                while faces.len() > KEPT_FACES {
                    faces.remove(0); // dropping the face closes it
                }
                faces.len() - 1
            }
        };
        faces[at].1.render(text, false)
    })?;
    (shaped.w > 0 && shaped.h > 0 && shaped.alpha.len() == (shaped.w * shaped.h) as usize).then_some(shaped)
}

/// `text` (one left-to-right line) in the face file `path` at `px` (its em in pixels). `None` when the
/// file is missing or lacks a letter of `text`, the text facade is unavailable or nothing renders: the
/// caller draws its own face.
pub fn caption_run(path: &Path, px: i32, text: &str) -> Option<CaptionRun> {
    if text.is_empty() || px <= 0 {
        return None;
    }
    let key: Key = (path.to_path_buf(), px, text.to_string());
    if let Some(run) = LINES.with(|lines| lines.borrow().iter().find(|(k, _)| *k == key).map(|(_, r)| *r)) {
        return Some(run);
    }
    if !covers(path, text) {
        return None;
    }
    let shaped = shape(path, px, text)?;
    let rgba: Vec<u8> = shaped.alpha.iter().flat_map(|&a| [a, a, a, a]).collect();
    let tex = super::gfx::upload_rgba(0, shaped.w, shaped.h, rgba.as_ptr());
    if tex == 0 {
        return None;
    }
    let run = CaptionRun { tex, w: shaped.w, h: shaped.h, ascent: shaped.ascent };
    LINES.with(|lines| {
        let mut lines = lines.borrow_mut();
        lines.push((key, run));
        while lines.len() > CACHE_LINES {
            let (_, old) = lines.remove(0);
            super::gfx::delete_tex(old.tex);
        }
    });
    Some(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The preview refuses a line its face cannot draw, from the face's own cmap: Atkinson Hyperlegible
    /// is Latin only, so the Cyrillic sample falls back to Inter while Open Sans draws it; a missing file
    /// maps nothing. (No texture is touched: the refusal comes before any shaping.)
    #[test]
    fn a_line_with_a_letter_the_face_lacks_is_refused() {
        let pkg = super::super::rtl::asset_dir();
        assert!(covers(&pkg.join("subfont-atkinson-bold.ttf"), "This is how"));
        assert!(!covers(&pkg.join("subfont-atkinson-bold.ttf"), "Так будут выглядеть"));
        assert!(caption_run(&pkg.join("subfont-atkinson-bold.ttf"), 36, "Так").is_none());
        assert!(covers(&pkg.join("subfont-opensans-bold.ttf"), "Так будут выглядеть"));
        assert!(!covers(&pkg.join("no-such-face.ttf"), "H"));
    }
}

#[cfg(test)]
mod native_tests {
    //! Against the HOST build of the bundle and the shipped faces in `pkg/`, ignored by default like
    //! `rtl.rs`'s native tests (`make check-ass` runs them with `--include-ignored`).
    use super::*;

    #[test]
    #[ignore = "needs the host libass-plx (make libass-host)"]
    fn a_shipped_subtitle_face_renders_a_line() {
        let pkg = super::super::rtl::asset_dir();
        for file in ["subfont-atkinson-bold.ttf", "subfont-opensans-bold.ttf", "subfont-arimo-bold.ttf"] {
            let small = shape(&pkg.join(file), 36, "Hxg").unwrap_or_else(|| panic!("{file} rendered nothing"));
            let large = shape(&pkg.join(file), 72, "Hxg").unwrap();
            assert!(small.w > 20 && small.h > 20 && small.ascent > 0 && small.ascent < small.h, "{file}: {}x{} ascent {}", small.w, small.h, small.ascent);
            assert!(large.w > small.w * 3 / 2, "{file}: twice the em is wider");
            assert!(small.alpha.iter().any(|&a| a > 200), "{file}: solid ink");
        }
        assert!(caption_run(&pkg.join("no-such-face.ttf"), 36, "Hxg").is_none(), "a missing file draws nothing (before any upload)");
        assert!(caption_run(&pkg.join("subfont-atkinson-bold.ttf"), 36, "Так").is_none(), "a letter the face lacks: the caller draws Inter");
    }
}
