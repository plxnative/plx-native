//! **A caption line in an arbitrary face**, for the subtitle style page's preview of the
//! viewer's subtitle font (Settings > Audio & Subtitles > Subtitle position / size > Custom).
//!
//! The application's own text renderer draws only its bundled UI faces (SDL2_ttf over Inter and the
//! script fallbacks), while a text subtitle is drawn by libass in whichever face the viewer picked
//! (Atkinson Hyperlegible, Open Sans, Arimo, the television's LG Display). The subtitle style preview
//! must show the picked face, so it shapes and rasterizes its lines through the same bundled text
//! facade `rtl.rs` binds for Arabic and Hebrew (HarfBuzz and FreeType in `libass-plx`, which open any
//! face file at a pixel size), and uploads each line as a premultiplied WHITE texture the caller
//! tints: once in the outline ink at the outline's offsets, once in the caption ink.
//!
//! Main thread only (it uploads textures). A handful of lines are cached by (file, size, text), so a
//! preview that redraws without changing costs no shaping; the oldest is deleted past the cap.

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

thread_local! {
    static LINES: RefCell<Vec<(Key, CaptionRun)>> = const { RefCell::new(Vec::new()) };
    static FACES: RefCell<Vec<((PathBuf, i32), *mut std::os::raw::c_void)>> = const { RefCell::new(Vec::new()) };
}

/// The face `path` at `px`, opened once per size and kept for the process (handles are small; the
/// preview asks a few sizes at most).
fn face(path: &Path, px: i32) -> Option<std::mem::ManuallyDrop<super::rtl::Face>> {
    FACES.with(|faces| {
        let mut faces = faces.borrow_mut();
        if let Some((_, p)) = faces.iter().find(|((f, s), _)| f == path && *s == px) {
            return Some(unsafe { super::rtl::Face::borrow_raw(*p) });
        }
        let opened = super::rtl::Face::open(path, px)?.into_raw();
        faces.push(((path.to_path_buf(), px), opened));
        Some(unsafe { super::rtl::Face::borrow_raw(opened) })
    })
}

/// Shape and rasterize `text` in `path` at `px`: the coverage box, before any upload.
fn shape(path: &Path, px: i32, text: &str) -> Option<super::rtl::Shaped> {
    let shaped = face(path, px)?.render(text, false)?;
    (shaped.w > 0 && shaped.h > 0 && shaped.alpha.len() == (shaped.w * shaped.h) as usize).then_some(shaped)
}

/// `text` (one left-to-right line) in the face file `path` at `px` (its em in pixels). `None` when the
/// file is missing, the text facade is unavailable or nothing renders: the caller draws its own face.
pub fn caption_run(path: &Path, px: i32, text: &str) -> Option<CaptionRun> {
    if text.is_empty() || px <= 0 || !path.is_file() {
        return None;
    }
    let key: Key = (path.to_path_buf(), px, text.to_string());
    if let Some(run) = LINES.with(|lines| lines.borrow().iter().find(|(k, _)| *k == key).map(|(_, r)| *r)) {
        return Some(run);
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
    }
}
