//! Input mode indicator: a language bar button registered as
//! `GUID_LBI_INPUTMODE`, which Windows shows in the taskbar ("あ" / "A").
//! Left-clicking toggles the IME on and off; right-clicking opens the menu.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Factory, ID2D1RenderTarget,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWriteCreateFactory, IDWriteFactory,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS, CreateBitmap,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FW_BOLD, GdiFlush, HBITMAP, HDC,
    HGDIOBJ, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows::Win32::UI::TextServices::{
    GUID_LBI_INPUTMODE, ITfLangBarItem, ITfLangBarItem_Impl, ITfLangBarItemButton,
    ITfLangBarItemButton_Impl, ITfLangBarItemSink, ITfMenu, ITfSource, ITfSource_Impl,
    TF_LANGBARITEMINFO, TF_LBI_CLK_LEFT, TF_LBI_CLK_RIGHT, TF_LBI_ICON, TF_LBI_STYLE_BTN_BUTTON,
    TF_LBI_STYLE_SHOWNINTRAY, TF_LBI_TEXT, TF_LBI_TOOLTIP, TF_LBMENUF_CHECKED,
    TF_LBMENUF_RADIOCHECKED, TF_LBMENUF_SEPARATOR, TfLBIClick,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO, SM_CXSMICON};
use windows_core::{BSTR, GUID, IUnknown, Interface, Ref, Result, implement, w};
use windows_numerics::Vector2;

use crate::CLSID_SWEET_IME;
use crate::candidate_window::{create_text_format, rgb, wide};
use crate::pixels::PRIVATE_RED;

const SINK_COOKIE: u32 = 0x5357_4545;
// olectl.h
const CONNECT_E_NOCONNECTION: windows_core::HRESULT = windows_core::HRESULT(0x8004_0200_u32 as i32);
const CONNECT_E_CANNOTCONNECT: windows_core::HRESULT =
    windows_core::HRESULT(0x8004_0202_u32 as i32);

/// Menu commands shared by the popup menu and `ITfMenu`.
pub const MENU_ROMAN: u32 = 1;
pub const MENU_DIRECT: u32 = 2;
pub const MENU_PRIVATE: u32 = 3;
pub const MENU_SETTINGS: u32 = 4;
pub const MENU_ABOUT: u32 = 5;

/// Events delivered from the taskbar language bar item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ButtonEvent {
    LeftClick,
    RightClick(POINT),
    Menu(u32),
}

struct MenuEntry {
    id: u32,
    label: &'static str,
    flags: u32,
}

/// The taskbar menu: input modes as a radio pair, the private-mode switch,
/// then the settings app. `open` is the IME on/off state.
fn menu_entries(open: bool, private: bool) -> [MenuEntry; 7] {
    let radio = |checked: bool| if checked { TF_LBMENUF_RADIOCHECKED } else { 0 };
    let check = |checked: bool| if checked { TF_LBMENUF_CHECKED } else { 0 };
    [
        MenuEntry {
            id: MENU_ROMAN,
            label: "ローマ字",
            flags: radio(open),
        },
        MenuEntry {
            id: MENU_DIRECT,
            label: "直接入力",
            flags: radio(!open),
        },
        MenuEntry {
            id: 0,
            label: "",
            flags: TF_LBMENUF_SEPARATOR,
        },
        MenuEntry {
            id: MENU_PRIVATE,
            label: "プライベートモード",
            flags: check(private),
        },
        MenuEntry {
            id: 0,
            label: "",
            flags: TF_LBMENUF_SEPARATOR,
        },
        MenuEntry {
            id: MENU_SETTINGS,
            label: "設定",
            flags: 0,
        },
        MenuEntry {
            id: MENU_ABOUT,
            label: "Sweet IME について",
            flags: 0,
        },
    ]
}

type ButtonHandler = Box<dyn Fn(ButtonEvent)>;

#[implement(ITfLangBarItemButton, ITfLangBarItem, ITfSource)]
pub struct ModeButton {
    open: Cell<bool>,
    private: Cell<bool>,
    /// Private mode applies only to this process because saving it failed.
    private_local: Cell<bool>,
    detached: Cell<bool>,
    next_cookie: Cell<u32>,
    sinks: RefCell<Vec<(u32, ITfLangBarItemSink)>>,
    on_event: RefCell<Option<ButtonHandler>>,
}

impl ModeButton {
    pub(crate) fn new(open: bool, private: bool, on_event: impl Fn(ButtonEvent) + 'static) -> Self {
        Self {
            open: Cell::new(open),
            private: Cell::new(private),
            private_local: Cell::new(false),
            detached: Cell::new(false),
            next_cookie: Cell::new(SINK_COOKIE),
            sinks: RefCell::new(Vec::new()),
            on_event: RefCell::new(Some(Box::new(on_event))),
        }
    }

    /// Updates the shown mode and notifies the language bar.
    pub fn set_open(&self, open: bool) {
        if self.open.replace(open) == open {
            return;
        }
        self.notify();
    }

    /// Updates the private-mode marker and notifies the language bar.
    pub fn set_private(&self, private: bool) {
        self.private_local.set(false);
        if self.private.replace(private) == private {
            return;
        }
        self.notify();
    }

    /// Shows that private mode is on only in this application because the
    /// setting could not be saved.
    pub fn set_private_local_only(&self) {
        self.private_local.set(true);
        if !self.private.replace(true) {
            self.notify();
        }
    }

    fn notify(&self) {
        let sinks: Vec<_> = match self.sinks.try_borrow() {
            Ok(s) => s.iter().map(|(_, s)| s.clone()).collect(),
            Err(_) => return,
        };
        for sink in sinks {
            unsafe {
                let _ = sink.OnUpdate(TF_LBI_ICON | TF_LBI_TEXT | TF_LBI_TOOLTIP);
            }
        }
    }

    /// Drops the event handler (it references the text service).
    pub fn detach(&self) {
        self.detached.set(true);
        if let Ok(mut f) = self.on_event.try_borrow_mut() {
            f.take();
        }
        if let Ok(mut s) = self.sinks.try_borrow_mut() {
            s.clear();
        }
    }

    fn dispatch(&self, event: ButtonEvent) {
        if self.detached.get() {
            return;
        }
        // Take the handler out across the call: left-click re-enters set_open,
        // and right-click runs the popup menu's modal message loop.
        let f = self.on_event.borrow_mut().take();
        if let Some(f) = f {
            f(event);
            if !self.detached.get() {
                let mut slot = self.on_event.borrow_mut();
                if slot.is_none() {
                    *slot = Some(f);
                }
            }
        }
    }

    fn label(&self) -> &'static str {
        if self.open.get() { "あ" } else { "A" }
    }
}

impl ITfLangBarItem_Impl for ModeButton_Impl {
    fn GetInfo(&self, pinfo: *mut TF_LANGBARITEMINFO) -> Result<()> {
        crate::guard(|| {
            if pinfo.is_null() {
                return Err(E_INVALIDARG.into());
            }
            let mut desc = [0u16; 32];
            for (d, s) in desc.iter_mut().zip("Sweet IME input mode".encode_utf16()) {
                *d = s;
            }
            unsafe {
                *pinfo = TF_LANGBARITEMINFO {
                    clsidService: CLSID_SWEET_IME,
                    guidItem: GUID_LBI_INPUTMODE,
                    // Windows 8/10/11 Input Indicator requires TF_LBI_STYLE_BTN_BUTTON
                    // on GUID_LBI_INPUTMODE and delivers right-clicks via OnClick.
                    dwStyle: TF_LBI_STYLE_BTN_BUTTON | TF_LBI_STYLE_SHOWNINTRAY,
                    ulSort: 0,
                    szDescription: desc,
                };
            }
            Ok(())
        })
    }

    fn GetStatus(&self) -> Result<u32> {
        crate::guard(|| Ok(0))
    }

    fn Show(&self, _fshow: windows_core::BOOL) -> Result<()> {
        crate::guard(|| Ok(()))
    }

    fn GetTooltipString(&self) -> Result<BSTR> {
        crate::guard(|| {
            let mut text = if self.open.get() {
                "ひらがな (Sweet IME)"
            } else {
                "半角英数 (Sweet IME)"
            }
            .to_string();
            if self.private.get() {
                text.push_str(if self.private_local.get() {
                    "・プライベートモード（設定を保存できず、このアプリだけで有効）"
                } else {
                    "・プライベートモード"
                });
            }
            text.push_str("・左クリックで切替・右クリックでメニュー");
            Ok(BSTR::from(text))
        })
    }
}

impl ITfLangBarItemButton_Impl for ModeButton_Impl {
    fn OnClick(&self, click: TfLBIClick, pt: &POINT, _area: *const RECT) -> Result<()> {
        crate::guard(|| {
            if click == TF_LBI_CLK_LEFT {
                self.dispatch(ButtonEvent::LeftClick);
            } else if click == TF_LBI_CLK_RIGHT {
                self.dispatch(ButtonEvent::RightClick(*pt));
            }
            Ok(())
        })
    }

    fn InitMenu(&self, pmenu: Ref<ITfMenu>) -> Result<()> {
        crate::guard(|| {
            let menu = pmenu.ok()?;
            for entry in menu_entries(self.open.get(), self.private.get()) {
                let text: Vec<u16> = entry.label.encode_utf16().collect();
                unsafe {
                    menu.AddMenuItem(
                        entry.id,
                        entry.flags,
                        HBITMAP::default(),
                        HBITMAP::default(),
                        &text,
                        std::ptr::null_mut(),
                    )?;
                }
            }
            Ok(())
        })
    }

    fn OnMenuSelect(&self, wid: u32) -> Result<()> {
        crate::guard(|| {
            self.dispatch(ButtonEvent::Menu(wid));
            Ok(())
        })
    }

    fn GetIcon(&self) -> Result<HICON> {
        // The caller owns (and destroys) the returned icon.
        crate::guard(|| make_icon(self.label(), self.private.get()))
    }

    fn GetText(&self) -> Result<BSTR> {
        crate::guard(|| Ok(BSTR::from(self.label())))
    }
}

impl ITfSource_Impl for ModeButton_Impl {
    fn AdviseSink(&self, riid: *const GUID, punk: Ref<IUnknown>) -> Result<u32> {
        crate::guard(|| {
            if riid.is_null() || unsafe { *riid } != ITfLangBarItemSink::IID {
                return Err(CONNECT_E_CANNOTCONNECT.into());
            }
            let sink: ITfLangBarItemSink = punk.ok()?.cast()?;
            let mut cookie = self.next_cookie.get();
            let mut sinks = self
                .sinks
                .try_borrow_mut()
                .map_err(|_| windows_core::Error::from(CONNECT_E_CANNOTCONNECT))?;
            while cookie == 0 || sinks.iter().any(|(c, _)| *c == cookie) {
                cookie = cookie.wrapping_add(1);
            }
            self.next_cookie.set(cookie.wrapping_add(1));
            sinks.push((cookie, sink));
            Ok(cookie)
        })
    }

    fn UnadviseSink(&self, cookie: u32) -> Result<()> {
        crate::guard(|| {
            let Ok(mut sinks) = self.sinks.try_borrow_mut() else {
                return Err(CONNECT_E_NOCONNECTION.into());
            };
            let Some(pos) = sinks.iter().position(|(c, _)| *c == cookie) else {
                return Err(CONNECT_E_NOCONNECTION.into());
            };
            sinks.remove(pos);
            Ok(())
        })
    }
}

/// Whether the taskbar uses the light theme (dark glyph needed).
fn light_taskbar() -> bool {
    crate::candidate_window::read_dword(
        w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
        w!("SystemUsesLightTheme"),
    )
    .is_some_and(|v| v != 0)
}

fn render_icon_d2d(dc: HDC, size: i32, text: &str, light: bool, private: bool) -> Result<()> {
    let d2d: ID2D1Factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }?;
    let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?;
    let font_size = size as f32 * if text == "A" { 0.94 } else { 0.90 };
    let format = create_text_format(&dwrite, "", font_size, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
    unsafe {
        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    }
    let side = size as f32;
    let layout = unsafe { dwrite.CreateTextLayout(&wide(text), &format, side, side)? };
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    let target = unsafe { d2d.CreateDCRenderTarget(&props)? };
    let rc = RECT {
        left: 0,
        top: 0,
        right: size,
        bottom: size,
    };
    unsafe { target.BindDC(dc, &rc)? };
    let rt: ID2D1RenderTarget = target.cast()?;
    let fg = if light {
        rgb(24, 24, 24, 1.0)
    } else {
        rgb(255, 255, 255, 1.0)
    };
    let halo_col = if light {
        rgb(255, 255, 255, 0.78)
    } else {
        rgb(20, 20, 20, 0.80)
    };
    let red_col = rgb(
        PRIVATE_RED.0 as u8,
        PRIVATE_RED.1 as u8,
        PRIVATE_RED.2 as u8,
        1.0,
    );
    unsafe {
        rt.SetDpi(96.0, 96.0);
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let fg_brush = rt.CreateSolidColorBrush(&fg, None)?;
        let private_brushes = if private {
            Some((
                rt.CreateSolidColorBrush(&halo_col, None)?,
                rt.CreateSolidColorBrush(&red_col, None)?,
            ))
        } else {
            None
        };
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));
        rt.DrawTextLayout(
            Vector2 {
                X: 0.0,
                Y: -side * 0.03,
            },
            &layout,
            &fg_brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
        );
        if let Some((halo_brush, red_brush)) = private_brushes {
            let radius = (side * 0.165).max(2.2);
            let center = Vector2 {
                X: side - radius - 0.5,
                Y: side - radius - 0.5,
            };
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: center,
                    radiusX: radius + 0.8,
                    radiusY: radius + 0.8,
                },
                &halo_brush,
            );
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: center,
                    radiusX: radius,
                    radiusY: radius,
                },
                &red_brush,
            );
        }
        rt.EndDraw(None, None)
    }
}

unsafe fn draw_icon_gdi(
    dc: HDC,
    bits: *mut std::ffi::c_void,
    size: i32,
    text: &str,
    light: bool,
    private: bool,
) {
    unsafe {
        // GDI text has no alpha: draw white on black and use coverage as premultiplied alpha.
        let font = CreateFontW(
            -(size * 15 / 16),
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Yu Gothic UI"),
        );
        let old_font = SelectObject(dc, HGDIOBJ(font.0));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, windows::Win32::Foundation::COLORREF(0xFF_FF_FF));
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: size,
            bottom: size,
        };
        let mut wtext: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            dc,
            &mut wtext,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        let _ = GdiFlush();
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize);
        for p in px.iter_mut() {
            let r = (*p >> 16) & 0xFF;
            let g = (*p >> 8) & 0xFF;
            let b = *p & 0xFF;
            let a = r.max(g).max(b);
            let ch = if light { 0 } else { a };
            *p = (a << 24) | (ch << 16) | (ch << 8) | ch;
        }
        if private {
            let radius = (size as f32 * 0.165).max(2.2);
            let center = (size as f32 - radius - 0.5, size as f32 - radius - 0.5);
            crate::pixels::paint_private_dot(px, size, size, center, radius, true);
        }
        SelectObject(dc, old_font);
        let _ = DeleteObject(HGDIOBJ(font.0));
    }
}

/// Renders `text` into a small-icon-sized HICON with premultiplied alpha.
fn make_icon(text: &str, private: bool) -> Result<HICON> {
    let dpi = unsafe { GetDpiForSystem() }.max(96);
    let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) }.max(16);
    let light = light_taskbar();
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return Err(E_FAIL.into());
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bmp) => bmp,
            Err(e) => {
                let _ = DeleteDC(dc);
                return Err(e);
            }
        };
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color.0));
            let _ = DeleteDC(dc);
            return Err(E_FAIL.into());
        }
        let old_bmp = SelectObject(dc, HGDIOBJ(color.0));
        if render_icon_d2d(dc, size, text, light, private).is_err() {
            draw_icon_gdi(dc, bits, size, text, light, private);
        }
        let _ = GdiFlush();
        SelectObject(dc, old_bmp);
        let _ = DeleteDC(dc);
        let stride = (size as usize).div_ceil(16) * 2;
        let mask_bits = vec![0u8; stride * size as usize];
        let mask = CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr().cast()));
        if mask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(color.0));
            return Err(E_FAIL.into());
        }
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&info);
        let _ = DeleteObject(HGDIOBJ(mask.0));
        let _ = DeleteObject(HGDIOBJ(color.0));
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use windows::Win32::Graphics::Gdi::GetDIBits;
    use windows::Win32::UI::TextServices::{
        ITfLangBarItemSink_Impl, ITfMenu_Impl, TF_LBI_STYLE_BTN_MENU,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo};
    use windows_core::{ComObject, OutRef, PCWSTR};

    #[implement(ITfLangBarItemSink)]
    struct Sink(Rc<Cell<u32>>);

    impl ITfLangBarItemSink_Impl for Sink_Impl {
        fn OnUpdate(&self, flags: u32) -> Result<()> {
            self.0.set(self.0.get() | flags);
            Ok(())
        }
    }

    #[implement(ITfMenu)]
    struct RecordingMenu(Rc<RefCell<Vec<(u32, u32, String)>>>);

    impl ITfMenu_Impl for RecordingMenu_Impl {
        fn AddMenuItem(
            &self,
            uid: u32,
            dwflags: u32,
            _hbmp: HBITMAP,
            _hbmpmask: HBITMAP,
            pch: &PCWSTR,
            cch: u32,
            _ppmenu: OutRef<ITfMenu>,
        ) -> Result<()> {
            let text = if pch.is_null() || cch == 0 {
                String::new()
            } else {
                let wide = unsafe { std::slice::from_raw_parts(pch.0, cch as usize) };
                String::from_utf16_lossy(wide)
            };
            self.0.borrow_mut().push((uid, dwflags, text));
            Ok(())
        }
    }

    #[test]
    fn init_menu_adds_the_taskbar_items() {
        let recorded = Rc::new(RefCell::new(Vec::new()));
        let menu: ITfMenu = RecordingMenu(recorded.clone()).into();
        let obj = ComObject::new(ModeButton::new(true, false, |_| {}));
        let button: ITfLangBarItemButton = obj.to_interface();
        unsafe {
            button.InitMenu(&menu).unwrap();
        }
        let items = recorded.borrow();
        assert_eq!(items.len(), 7);
        assert_eq!(
            items[0],
            (MENU_ROMAN, TF_LBMENUF_RADIOCHECKED, "ローマ字".into())
        );
        assert_eq!(items[1].0, MENU_DIRECT);
        assert_eq!(items[2].1, TF_LBMENUF_SEPARATOR);
        assert_eq!(items[3], (MENU_PRIVATE, 0, "プライベートモード".into()));
        assert_eq!(items[5].2, "設定");
        assert_eq!(items[6].2, "Sweet IME について");
    }

    #[test]
    fn button_reports_mode_clicks_and_multiple_sinks() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let e2 = events.clone();
        let obj = ComObject::new(ModeButton::new(true, false, move |ev| {
            e2.borrow_mut().push(ev)
        }));
        let button: ITfLangBarItemButton = obj.to_interface();
        unsafe {
            let mut info = TF_LANGBARITEMINFO::default();
            button.GetInfo(&mut info).unwrap();
            assert_eq!(info.guidItem, GUID_LBI_INPUTMODE);
            assert_eq!(info.clsidService, CLSID_SWEET_IME);
            assert_eq!(
                info.dwStyle,
                TF_LBI_STYLE_BTN_BUTTON | TF_LBI_STYLE_SHOWNINTRAY
            );
            assert_eq!(info.dwStyle & TF_LBI_STYLE_BTN_MENU, 0);
            assert_eq!(button.GetText().unwrap().to_string(), "あ");

            let updates1 = Rc::new(Cell::new(0));
            let updates2 = Rc::new(Cell::new(0));
            let sink1: ITfLangBarItemSink = Sink(updates1.clone()).into();
            let sink2: ITfLangBarItemSink = Sink(updates2.clone()).into();
            let src: ITfSource = button.cast().unwrap();
            let cookie1 = src.AdviseSink(&ITfLangBarItemSink::IID, &sink1).unwrap();
            let cookie2 = src.AdviseSink(&ITfLangBarItemSink::IID, &sink2).unwrap();
            assert_ne!(cookie1, cookie2);

            obj.set_open(false);
            assert_eq!(button.GetText().unwrap().to_string(), "A");
            assert_ne!(updates1.get() & TF_LBI_ICON, 0);
            assert_ne!(updates2.get() & TF_LBI_ICON, 0);

            src.UnadviseSink(cookie1).unwrap();
            updates1.set(0);
            updates2.set(0);
            obj.set_private(true);
            assert_eq!(updates1.get(), 0);
            assert_ne!(updates2.get() & TF_LBI_ICON, 0);

            let pt = POINT { x: 120, y: 340 };
            button
                .OnClick(TF_LBI_CLK_LEFT, pt, &RECT::default())
                .unwrap();
            button
                .OnClick(TF_LBI_CLK_RIGHT, pt, &RECT::default())
                .unwrap();
            button.OnMenuSelect(MENU_SETTINGS).unwrap();
            assert_eq!(
                *events.borrow(),
                vec![
                    ButtonEvent::LeftClick,
                    ButtonEvent::RightClick(pt),
                    ButtonEvent::Menu(MENU_SETTINGS),
                ]
            );

            src.UnadviseSink(cookie2).unwrap();
            obj.detach();
            button
                .OnClick(TF_LBI_CLK_LEFT, pt, &RECT::default())
                .unwrap();
            button.OnMenuSelect(MENU_ABOUT).unwrap();
            assert_eq!(events.borrow().len(), 3);
        }
    }

    #[test]
    fn detach_during_dispatch_prevents_restoring_handler() {
        let slot: Rc<RefCell<Option<ComObject<ModeButton>>>> = Rc::new(RefCell::new(None));
        let slot2 = slot.clone();
        let calls = Rc::new(Cell::new(0));
        let calls2 = calls.clone();
        let obj = ComObject::new(ModeButton::new(true, false, move |_| {
            calls2.set(calls2.get() + 1);
            if let Some(b) = slot2.borrow().as_ref() {
                b.detach();
            }
        }));
        *slot.borrow_mut() = Some(obj.clone());
        let button: ITfLangBarItemButton = obj.to_interface();
        unsafe {
            button
                .OnClick(TF_LBI_CLK_LEFT, POINT::default(), &RECT::default())
                .unwrap();
            button
                .OnClick(TF_LBI_CLK_LEFT, POINT::default(), &RECT::default())
                .unwrap();
        }
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn icon_renders_premultiplied_glyph_and_red_private_dot() {
        for (t, private) in [("あ", false), ("A", false), ("あ", true)] {
            let icon = super::make_icon(t, private).expect("icon");
            assert!(!icon.is_invalid());
            unsafe {
                let mut info = ICONINFO::default();
                GetIconInfo(icon, &mut info).unwrap();
                let dc = CreateCompatibleDC(None);
                let mut bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_ne!(
                    GetDIBits(dc, info.hbmColor, 0, 0, None, &mut bmi, DIB_RGB_COLORS),
                    0
                );
                let w = bmi.bmiHeader.biWidth;
                let h = bmi.bmiHeader.biHeight.abs();
                assert!(w >= 16 && h >= 16);
                bmi.bmiHeader.biHeight = -h;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = BI_RGB.0;
                let mut pixels = vec![0u32; (w * h) as usize];
                assert_ne!(
                    GetDIBits(
                        dc,
                        info.hbmColor,
                        0,
                        h as u32,
                        Some(pixels.as_mut_ptr().cast()),
                        &mut bmi,
                        DIB_RGB_COLORS,
                    ),
                    0
                );
                assert_eq!(
                    pixels[0], 0,
                    "transparent background stays premultiplied zero"
                );
                assert!(
                    pixels.iter().any(|&p| (p >> 24) > 0),
                    "icon renders visible glyph pixels"
                );
                if private {
                    let has_red = pixels.iter().any(|&p| {
                        let a = (p >> 24) & 0xFF;
                        let r = (p >> 16) & 0xFF;
                        let g = (p >> 8) & 0xFF;
                        let b = p & 0xFF;
                        a == 0xFF && r > g && r > b
                    });
                    assert!(has_red, "private mode icon has an opaque red dot");
                }
                let _ = DeleteDC(dc);
                let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
                let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
                let _ = DestroyIcon(icon);
            }
        }
    }
}
