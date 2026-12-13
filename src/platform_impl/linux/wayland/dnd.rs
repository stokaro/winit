//! Files dragged onto a window from another application.
//!
//! The drag's `text/uri-list` is read as soon as it enters a window, so the
//! window reports the hovered files as on X11, and each `file:` URI becomes
//! a `HoveredFile` and, on the drop, a `DroppedFile` event. Other drags, and
//! lists with no local file, are refused. Only Copy is offered: a Move would
//! let the source delete the files once the window has them. The list is
//! read through the event loop, so a slow source does not hold up the
//! window.

use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use calloop::PostAction;
use tracing::warn;

use sctk::compositor::SurfaceData;
use sctk::data_device_manager::data_device::{DataDeviceData, DataDeviceHandler};
use sctk::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use sctk::data_device_manager::data_source::DataSourceHandler;
use sctk::data_device_manager::WritePipe;
use sctk::reexports::client::protocol::wl_data_device::WlDataDevice;
use sctk::reexports::client::protocol::wl_data_device_manager::DndAction;
use sctk::reexports::client::protocol::wl_data_source::WlDataSource;
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};

use crate::dpi::{LogicalPosition, PhysicalPosition};
use crate::event::WindowEvent;
use crate::platform_impl::wayland::state::WinitState;
use crate::platform_impl::wayland::{self, DeviceId, WindowId};

const URI_LIST: &str = "text/uri-list";

/// A longer list is refused; no drag of files needs more.
const LIST_LIMIT: usize = 16 << 20;

/// The drag over one of the windows, if any.
#[derive(Debug, Default)]
pub struct DndState {
    /// Counts drags, so that the list of an earlier one is ignored.
    generation: u64,
    drag: Option<Drag>,
}

#[derive(Debug)]
struct Drag {
    generation: u64,
    window_id: WindowId,
    offer: DragOffer,
    /// The dragged files, once their list is read.
    paths: Option<Vec<PathBuf>>,
    dropped: bool,
    /// The drag is over a surface of the window's frame, such as a drawn
    /// title bar, whose positions are not the window's.
    on_frame: bool,
}

impl WinitState {
    /// The list of the drag `generation` was read.
    fn dnd_files_read(&mut self, generation: u64, paths: Vec<PathBuf>) {
        let Some(drag) = self.dnd.drag.as_mut().filter(|drag| drag.generation == generation) else {
            return;
        };
        let window_id = drag.window_id;
        if drag.dropped {
            let drag = self.dnd.drag.take().expect("the drag is present");
            // `finish` tells the source that the window took the files.
            if !paths.is_empty() {
                drag.offer.finish();
            }
            for path in paths {
                self.events_sink.push_window_event(WindowEvent::DroppedFile(path), window_id);
            }
            drag.offer.destroy();
        } else if paths.is_empty() {
            // Nothing the window can take: the drop is refused.
            drag.offer.accept_mime_type(drag.offer.serial, None);
            drag.offer.set_actions(DndAction::empty(), DndAction::empty());
            drag.paths = Some(paths);
        } else {
            for path in &paths {
                self.events_sink
                    .push_window_event(WindowEvent::HoveredFile(path.clone()), window_id);
            }
            drag.paths = Some(paths);
        }
    }

    /// Report the drag position as the cursor's: the pointer itself sends
    /// nothing while a drag holds it.
    fn dnd_moved(&mut self, x: f64, y: f64) {
        let Some(drag) = self.dnd.drag.as_ref().filter(|drag| !drag.on_frame) else {
            return;
        };
        let window_id = drag.window_id;
        let Some(window) = self.windows.get_mut().get(&window_id) else {
            return;
        };
        let scale_factor = window.lock().unwrap().scale_factor();
        let position: PhysicalPosition<f64> = LogicalPosition::new(x, y).to_physical(scale_factor);
        let device_id = crate::event::DeviceId(crate::platform_impl::DeviceId::Wayland(DeviceId));
        self.events_sink
            .push_window_event(WindowEvent::CursorMoved { device_id, position }, window_id);
    }

    /// Forget the drag, which a new one replaces. A dropped drag whose list
    /// is still being read is given up, without `finish`.
    fn dnd_end(&mut self) {
        if let Some(drag) = self.dnd.drag.take() {
            // The data device destroys an offer that was not dropped. One
            // that was may be destroyed twice; the second request goes to a
            // dead proxy, which the connection ignores.
            if drag.dropped {
                drag.offer.destroy();
            }
        }
    }
}

impl DataDeviceHandler for WinitState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
        surface: &WlSurface,
    ) {
        self.dnd_end();
        let Some(offer) = data_device.data::<DataDeviceData>().and_then(DataDeviceData::drag_offer)
        else {
            return;
        };
        let parent = surface.data::<SurfaceData>().and_then(SurfaceData::parent_surface);
        let on_frame = parent.is_some();
        let window_id = wayland::make_wid(parent.unwrap_or(surface));
        let files = offer.with_mime_types(|types| types.iter().any(|mime| mime == URI_LIST));
        if !files || !self.windows.get_mut().contains_key(&window_id) {
            offer.accept_mime_type(offer.serial, None);
            offer.set_actions(DndAction::empty(), DndAction::empty());
            return;
        }
        let pipe = match offer.receive(URI_LIST.to_owned()) {
            Ok(pipe) => pipe,
            Err(error) => {
                warn!("Could not read the dragged files: {error}");
                offer.accept_mime_type(offer.serial, None);
                offer.set_actions(DndAction::empty(), DndAction::empty());
                return;
            },
        };
        self.dnd.generation += 1;
        let generation = self.dnd.generation;
        let mut list = Vec::new();
        let inserted = self.loop_handle.insert_source(pipe, move |(), file, state| {
            let mut buffer = [0; 4096];
            let mut file: &File = file.as_ref();
            // The pipe blocks: read once each time it is ready.
            match file.read(&mut buffer) {
                Ok(0) => {
                    state.dnd_files_read(generation, decode_uri_list(&list));
                    PostAction::Remove
                },
                Ok(read) if list.len() + read <= LIST_LIMIT => {
                    list.extend_from_slice(&buffer[..read]);
                    PostAction::Continue
                },
                Ok(_) => {
                    warn!("The list of dragged files is longer than {LIST_LIMIT} bytes");
                    state.dnd_files_read(generation, Vec::new());
                    PostAction::Remove
                },
                Err(error) if error.kind() == ErrorKind::Interrupted => PostAction::Continue,
                Err(error) => {
                    warn!("Could not read the dragged files: {error}");
                    state.dnd_files_read(generation, Vec::new());
                    PostAction::Remove
                },
            }
        });
        if let Err(error) = inserted {
            warn!("Could not read the dragged files: {}", error.error);
            offer.accept_mime_type(offer.serial, None);
            offer.set_actions(DndAction::empty(), DndAction::empty());
            return;
        }
        offer.accept_mime_type(offer.serial, Some(URI_LIST.to_owned()));
        offer.set_actions(DndAction::Copy, DndAction::Copy);
        self.dnd.drag =
            Some(Drag { generation, window_id, offer, paths: None, dropped: false, on_frame });
        self.dnd_moved(x, y);
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        // After a drop the files are still read and then delivered.
        if self.dnd.drag.as_ref().map_or(true, |drag| drag.dropped) {
            return;
        }
        let drag = self.dnd.drag.take().expect("the drag is present");
        if drag.paths.is_some_and(|paths| !paths.is_empty()) {
            self.events_sink.push_window_event(WindowEvent::HoveredFileCancelled, drag.window_id);
        }
        // The drag reported its position as the cursor's; the pointer is
        // gone from the window now, or held by a canceled drag.
        if !drag.on_frame {
            let device_id =
                crate::event::DeviceId(crate::platform_impl::DeviceId::Wayland(DeviceId));
            self.events_sink
                .push_window_event(WindowEvent::CursorLeft { device_id }, drag.window_id);
        }
    }

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, x: f64, y: f64) {
        self.dnd_moved(x, y);
    }

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}

    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        let Some(drag) = &mut self.dnd.drag else {
            return;
        };
        drag.dropped = true;
        if let Some(paths) = drag.paths.take() {
            let generation = drag.generation;
            self.dnd_files_read(generation, paths);
        }
    }
}

impl DataOfferHandler for WinitState {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

/// Winit offers no data of its own: no source exists to send events.
impl DataSourceHandler for WinitState {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: String,
        _: WritePipe,
    ) {
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}

    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
}

/// The local paths of the `file:` URIs in a `text/uri-list`.
fn decode_uri_list(list: &[u8]) -> Vec<PathBuf> {
    list.split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .filter_map(file_uri_path)
        .collect()
}

/// The path of a `file:` URI on this machine.
fn file_uri_path(uri: &[u8]) -> Option<PathBuf> {
    let rest = uri.strip_prefix(b"file:")?;
    let path = match rest.strip_prefix(b"//") {
        Some(authority) => {
            let start = authority.iter().position(|byte| *byte == b'/')?;
            let host = &authority[..start];
            if !host.is_empty() && host != b"localhost" {
                return None;
            }
            &authority[start..]
        },
        None => rest,
    };
    if !path.starts_with(b"/") {
        return None;
    }
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.iter();
    while let Some(&byte) = bytes.next() {
        if byte == b'%' {
            let high = (*bytes.next()? as char).to_digit(16)?;
            let low = (*bytes.next()? as char).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    Some(PathBuf::from(OsString::from_vec(decoded)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_list_gives_the_local_files() {
        let list = b"# from a file manager\r\nfile:///home/user/A%20b.txt\r\nfile://localhost/tmp/\
                     %C3%A9t%C3%A9\r\nhttps://example.com/x\r\nfile://other/share/x\r\nfile:/plain\n";
        assert_eq!(decode_uri_list(list), [
            PathBuf::from("/home/user/A b.txt"),
            PathBuf::from("/tmp/été"),
            PathBuf::from("/plain"),
        ]);
    }

    #[test]
    fn a_malformed_escape_is_left_out() {
        assert_eq!(decode_uri_list(b"file:///a%2\r\nfile:///b%zz\r\nfile:///c"), [PathBuf::from(
            "/c"
        )]);
    }
}
