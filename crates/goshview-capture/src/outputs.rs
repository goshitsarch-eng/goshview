//! Following `wl_output` and `zxdg_output_v1`, and listing displays from them.

use goshview_media::Display;
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use crate::Error;

/// What one output has said about itself. The `u32` user data of its proxies
/// is its registry name, `global`.
#[derive(Debug)]
pub(crate) struct Output {
    pub global: u32,
    pub proxy: wl_output::WlOutput,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    /// Empty until the compositor has described the output.
    pub name: String,
    description: String,
    xdg_description: String,
    make: String,
    model: String,
    position: (i32, i32),
    rotated: bool,
    /// The current mode in pixels.
    pub mode: (i32, i32),
    pub refresh_hz: u32,
    int_scale: i32,
    logical_position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
}

impl Output {
    fn display(&self) -> Option<Display> {
        let (mut width, mut height) = self.mode;
        if self.rotated {
            std::mem::swap(&mut width, &mut height);
        }
        let mut scale = self.int_scale.max(1) as f32;
        let logical = self.logical_size.filter(|&(w, h)| w > 0 && h > 0);
        if width <= 0 || height <= 0 {
            let (w, h) = logical?;
            width = (w as f32 * scale).round() as i32;
            height = (h as f32 * scale).round() as i32;
        } else if let Some((w, _)) = logical {
            let exact = width as f32 / w as f32;
            if exact > 0.1 {
                scale = exact;
            }
        }
        let name = [&self.description, &self.xdg_description]
            .into_iter()
            .find(|d| !d.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                let made = format!("{} {}", self.make, self.model);
                match made.trim() {
                    "" => self.name.clone(),
                    made => made.into(),
                }
            });
        let (x, y) = self.logical_position.unwrap_or(self.position);
        Some(Display {
            id: self.name.clone(),
            name,
            x,
            y,
            width: width as u32,
            height: height as u32,
            refresh_hz: self.refresh_hz,
            scale,
            primary: false,
            headless: false,
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct Outputs {
    pub list: Vec<Output>,
    manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    /// Set when an output is described or goes away.
    pub changed: bool,
}

impl Outputs {
    pub fn get(&self, global: u32) -> Option<&Output> {
        self.list.iter().find(|o| o.global == global)
    }

    /// Binds the global if it is one of the two interfaces followed here.
    pub fn global<S>(
        &mut self,
        registry: &wl_registry::WlRegistry,
        global: u32,
        interface: &str,
        version: u32,
        qh: &QueueHandle<S>,
    ) where
        S: Dispatch<wl_output::WlOutput, u32>
            + Dispatch<zxdg_output_v1::ZxdgOutputV1, u32>
            + Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()>
            + 'static,
    {
        if interface == wl_output::WlOutput::interface().name {
            let proxy = registry.bind(global, version.min(4), qh, global);
            self.list.push(Output {
                global,
                proxy,
                xdg: None,
                name: String::new(),
                description: String::new(),
                xdg_description: String::new(),
                make: String::new(),
                model: String::new(),
                position: (0, 0),
                rotated: false,
                mode: (0, 0),
                refresh_hz: 0,
                int_scale: 1,
                logical_position: None,
                logical_size: None,
            });
        } else if interface == zxdg_output_manager_v1::ZxdgOutputManagerV1::interface().name
            && self.manager.is_none()
        {
            self.manager = Some(registry.bind(global, version.min(3), qh, ()));
        } else {
            return;
        }
        self.follow(qh);
    }

    /// Asks for the logical geometry of outputs not yet followed.
    fn follow<S>(&mut self, qh: &QueueHandle<S>)
    where
        S: Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> + 'static,
    {
        let Some(manager) = &self.manager else {
            return;
        };
        for output in self.list.iter_mut().filter(|o| o.xdg.is_none()) {
            output.xdg = Some(manager.get_xdg_output(&output.proxy, qh, output.global));
        }
    }

    pub fn remove(&mut self, global: u32) {
        let Some(index) = self.list.iter().position(|o| o.global == global) else {
            return;
        };
        let output = self.list.remove(index);
        if let Some(xdg) = output.xdg {
            xdg.destroy();
        }
        if output.proxy.version() >= 3 {
            output.proxy.release();
        }
        self.changed = true;
    }

    /// Names the outputs the compositor never named.
    pub fn name_the_rest(&mut self) {
        for output in self.list.iter_mut().filter(|o| o.name.is_empty()) {
            output.name = format!("wl_output-{}", output.global);
        }
    }

    pub fn output_event(&mut self, global: u32, event: wl_output::Event) {
        let has_manager = self.manager.is_some();
        let Some(output) = self.list.iter_mut().find(|o| o.global == global) else {
            return;
        };
        use wl_output::Event;
        match event {
            Event::Geometry {
                x,
                y,
                make,
                model,
                transform,
                ..
            } => {
                use wl_output::Transform;
                output.position = (x, y);
                output.make = make;
                output.model = model;
                output.rotated = matches!(
                    transform,
                    WEnum::Value(
                        Transform::_90
                            | Transform::_270
                            | Transform::Flipped90
                            | Transform::Flipped270
                    )
                );
            }
            Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => {
                output.mode = (width, height);
                if refresh > 0 {
                    output.refresh_hz = (refresh as u32 + 500) / 1000;
                }
            }
            Event::Scale { factor } if factor > 0 => output.int_scale = factor,
            Event::Name { name } => output.name = name,
            Event::Description { description } => output.description = description,
            Event::Done => {
                if output.name.is_empty() && !has_manager {
                    output.name = format!("wl_output-{global}");
                }
                self.changed = true;
            }
            _ => {}
        }
    }

    pub fn xdg_event(&mut self, global: u32, event: zxdg_output_v1::Event) {
        let Some(output) = self.list.iter_mut().find(|o| o.global == global) else {
            return;
        };
        use zxdg_output_v1::Event;
        match event {
            Event::LogicalPosition { x, y } => output.logical_position = Some((x, y)),
            Event::LogicalSize { width, height } => output.logical_size = Some((width, height)),
            Event::Name { name } if output.name.is_empty() => output.name = name,
            Event::Description { description } => output.xdg_description = description,
            Event::Done => {
                if output.name.is_empty() {
                    output.name = format!("wl_output-{global}");
                }
                self.changed = true;
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Listing(Outputs);

impl Dispatch<wl_registry::WlRegistry, ()> for Listing {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            state.0.global(registry, name, &interface, version, qh);
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Listing {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.0.output_event(*global, event);
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for Listing {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.0.xdg_event(*global, event);
    }
}

delegate_noop!(Listing: zxdg_output_manager_v1::ZxdgOutputManagerV1);

/// The displays as the Wayland server describes them. The first is primary.
pub(crate) fn list(is_headless: impl Fn(&str) -> bool) -> Result<Vec<Display>, Error> {
    let wayland = |e: &dyn std::fmt::Display| Error::Wayland(e.to_string());
    let connection = Connection::connect_to_env().map_err(|e| wayland(&e))?;
    let mut queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());

    let mut listing = Listing::default();
    queue.roundtrip(&mut listing).map_err(|e| wayland(&e))?;
    queue.roundtrip(&mut listing).map_err(|e| wayland(&e))?;
    listing.0.name_the_rest();

    let mut displays: Vec<Display> = listing.0.list.iter().filter_map(Output::display).collect();
    if let Some(first) = displays.first_mut() {
        first.primary = true;
    }
    for display in &mut displays {
        display.headless = is_headless(&display.id);
    }
    Ok(displays)
}
