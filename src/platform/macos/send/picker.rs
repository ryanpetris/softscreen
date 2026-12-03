use std::cell::Cell;
use std::sync::Arc;

use block2::RcBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSModalResponseCancel, NSPopUpButton, NSWindow,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, ns_string};
use tokio::sync::oneshot;
use winit::window::Window;

use super::super::content_view;
use crate::platform::casting::{Cancelled, Error};

struct Sheet(Option<MainThreadBound<Retained<NSWindow>>>);

impl Drop for Sheet {
    fn drop(&mut self) {
        if let Some(sheet) = self.0.take() {
            // The event loop can be joining the sender during shutdown.
            DispatchQueue::main().exec_async(move || {
                let mtm = MainThreadMarker::new().unwrap();
                let window = sheet.into_inner(mtm);
                if let Some(parent) = window.sheetParent() {
                    parent.endSheet_returnCode(&window, NSModalResponseCancel);
                }
            });
        }
    }
}

async fn sheet<T: Send + 'static>(
    window: Arc<Window>,
    present: impl FnOnce(MainThreadMarker, &NSWindow, oneshot::Sender<T>) -> Retained<NSWindow>
    + Send
    + 'static,
) -> Result<T, Error> {
    let (send, result) = oneshot::channel();
    let (opened, sheet) = oneshot::channel();
    DispatchQueue::main().exec_async(move || {
        if opened.is_closed() {
            return;
        }
        let mtm = MainThreadMarker::new().unwrap();
        let guard = content_view(&window)
            .and_then(|view| view.window())
            .map(|parent| Sheet(Some(MainThreadBound::new(present(mtm, &parent, send), mtm))));
        let _ = opened.send(guard);
    });
    let _sheet = sheet.await?.ok_or("The sender window is closed")?;
    Ok(result.await?)
}

pub(super) async fn source(
    window: Arc<Window>,
    title: &'static str,
    choices: Vec<(u32, String)>,
) -> Result<u32, Error> {
    if choices.is_empty() {
        return Err("No matching sources are available to share".into());
    }
    sheet(window, move |mtm, parent, send| {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.addButtonWithTitle(ns_string!("Share"));
        alert.addButtonWithTitle(ns_string!("Cancel"));
        let menu = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            NSRect::new(NSPoint::ZERO, NSSize::new(320.0, 28.0)),
            false,
        );
        for (_, label) in &choices {
            menu.addItemWithTitle(&NSString::from_str(label));
        }
        alert.setAccessoryView(Some(&menu));
        let send = Cell::new(Some(send));
        let handler = RcBlock::new(move |response| {
            let selection = usize::try_from(menu.indexOfSelectedItem())
                .ok()
                .and_then(|index| choices.get(index))
                .map(|(id, _)| *id);
            if let Some(send) = send.take() {
                let _ = send.send(
                    (response == NSAlertFirstButtonReturn)
                        .then_some(selection)
                        .flatten(),
                );
            }
        });
        alert.beginSheetModalForWindow_completionHandler(parent, Some(&handler));
        alert.window()
    })
    .await?
    .ok_or_else(|| Cancelled.into())
}
