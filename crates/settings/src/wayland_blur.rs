use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_compositor::WlCompositor, wl_region::WlRegion, wl_registry::WlRegistry,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1,
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};

#[derive(Default)]
pub(super) struct WindowBlur {
    binding: Option<BlurBinding>,
    initialized: bool,
}

impl WindowBlur {
    pub(super) fn sync(&mut self, frame: &sweet_ui::eframe::Frame, enabled: bool) {
        if enabled && !self.initialized {
            self.binding = BlurBinding::new(frame);
            self.initialized = true;
        }
        if let Some(binding) = &mut self.binding {
            binding.set_enabled(enabled);
        }
    }
}

struct BlurBinding {
    connection: Connection,
    compositor: WlCompositor,
    effect: ExtBackgroundEffectSurfaceV1,
    queue: QueueHandle<BlurBinding>,
    _events: EventQueue<BlurBinding>,
    enabled: bool,
}

impl BlurBinding {
    fn new(frame: &sweet_ui::eframe::Frame) -> Option<Self> {
        let RawDisplayHandle::Wayland(display) = frame.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Wayland(window) = frame.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: The root winit window owns both handles. Eframe keeps it
        // alive while the settings App and this guest connection are alive.
        // The guest uses a separate event queue and does not own the display.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        // SAFETY: This borrows the live wl_surface without taking its ownership.
        let surface_id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast()) }
                .ok()?;
        let surface = WlSurface::from_id(&connection, surface_id).ok()?;
        let (globals, events) = registry_queue_init::<Self>(&connection).ok()?;
        let queue = events.handle();
        let manager: ExtBackgroundEffectManagerV1 = globals.bind(&queue, 1..=1, ()).ok()?;
        let compositor = globals.bind(&queue, 1..=1, ()).ok()?;
        let effect = manager.get_background_effect(&surface, &queue, ());
        manager.destroy();
        globals.destroy();
        Some(Self {
            connection,
            compositor,
            effect,
            queue,
            _events: events,
            enabled: false,
        })
    }

    fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        if enabled {
            let region = self.compositor.create_region(&self.queue, ());
            // The compositor clips this to the surface, including after a resize.
            region.add(0, 0, i32::MAX, i32::MAX);
            self.effect.set_blur_region(Some(&region));
            region.destroy();
        } else {
            self.effect.set_blur_region(None);
        }
        // The renderer commits the surface with the next frame.
        let _ = self.connection.flush();
        self.enabled = enabled;
    }
}

impl Drop for BlurBinding {
    fn drop(&mut self) {
        self.effect.destroy();
        let _ = self.connection.flush();
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for BlurBinding {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(BlurBinding: ignore WlCompositor);
delegate_noop!(BlurBinding: ignore WlRegion);
delegate_noop!(BlurBinding: ignore ExtBackgroundEffectManagerV1);
delegate_noop!(BlurBinding: ignore ExtBackgroundEffectSurfaceV1);
