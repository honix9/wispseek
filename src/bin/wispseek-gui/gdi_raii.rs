//! Zero-overhead RAII guards for Win32 GDI handles (`HBRUSH`, `HPEN`, `HFONT`, `HBITMAP`,
//! `HGDIOBJ`) to eliminate leaked GDI objects across early returns in custom-draw handlers.

use windows_sys::Win32::Graphics::Gdi::{
    CreatePen, CreateSolidBrush, DeleteObject, SelectObject, HBRUSH, HDC, HGDIOBJ, HPEN,
};

/// Owns a Win32 GDI object handle and calls `DeleteObject` automatically on drop.
#[allow(dead_code)]
pub struct OwnedGdiObj {
    handle: HGDIOBJ,
}

#[allow(dead_code)]
impl OwnedGdiObj {
    /// Wraps an owned raw GDI handle (must not be a stock object).
    #[inline]
    pub fn from_raw(handle: HGDIOBJ) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self { handle })
        }
    }

    /// Creates an owned solid brush (`CreateSolidBrush`) that frees on drop.
    #[inline]
    pub fn solid_brush(color: u32) -> Option<Self> {
        // SAFETY: `CreateSolidBrush` is a pure GDI allocator returning null on failure.
        let h: HBRUSH = unsafe { CreateSolidBrush(color) };
        Self::from_raw(h as HGDIOBJ)
    }

    /// Creates an owned pen (`CreatePen`) that frees on drop.
    #[inline]
    pub fn pen(style: i32, width: i32, color: u32) -> Option<Self> {
        // SAFETY: `CreatePen` is a pure GDI allocator returning null on failure.
        let h: HPEN = unsafe { CreatePen(style, width, color) };
        Self::from_raw(h as HGDIOBJ)
    }

    /// Returns the underlying raw GDI handle.
    #[inline]
    pub fn raw(&self) -> HGDIOBJ {
        self.handle
    }

    /// Returns the underlying handle typed as `HBRUSH`.
    #[inline]
    pub fn as_brush(&self) -> HBRUSH {
        self.handle as HBRUSH
    }
}

impl Drop for OwnedGdiObj {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` is uniquely owned by this guard and non-null.
            unsafe {
                DeleteObject(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Restores the previously selected `HGDIOBJ` into `hdc` when dropped.
#[allow(dead_code)]
pub struct ScopedSelect {
    hdc: HDC,
    prev: HGDIOBJ,
}

#[allow(dead_code)]
impl ScopedSelect {
    /// Selects `obj` into `hdc` and returns a guard that restores the prior object on drop.
    ///
    /// # Safety
    /// Caller must ensure `hdc` remains valid for the lifetime of the returned guard and
    /// `obj` outlives this guard.
    #[inline]
    pub unsafe fn new(hdc: HDC, obj: HGDIOBJ) -> Self {
        let prev = if !hdc.is_null() && !obj.is_null() {
            SelectObject(hdc, obj)
        } else {
            std::ptr::null_mut()
        };
        Self { hdc, prev }
    }
}

impl Drop for ScopedSelect {
    fn drop(&mut self) {
        if !self.hdc.is_null() && !self.prev.is_null() {
            // SAFETY: Restores the original GDI object returned by `SelectObject`.
            unsafe {
                SelectObject(self.hdc, self.prev);
            }
            self.prev = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC, PS_SOLID};

    #[test]
    fn owned_gdi_brush_pen_and_scoped_select_clean_up_without_leaking() {
        // Creating and dropping 200 brushes/pens in a memory DC verifies valid GDI lifecycle.
        let hdc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        assert!(!hdc.is_null());
        for i in 0..200u32 {
            let brush = OwnedGdiObj::solid_brush(0x0010_2030 + i).expect("solid brush");
            let pen = OwnedGdiObj::pen(PS_SOLID, 1, 0x0040_5060).expect("pen");
            let _sel_b = unsafe { ScopedSelect::new(hdc, brush.raw()) };
            let _sel_p = unsafe { ScopedSelect::new(hdc, pen.raw()) };
        }
        unsafe {
            DeleteDC(hdc);
        }
    }
}
