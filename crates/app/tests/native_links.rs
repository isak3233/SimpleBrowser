use std::cell::RefCell;
use std::rc::Rc;

use slint::platform::software_renderer::MinimalSoftwareWindow;
use slint::platform::{Key, Platform, PointerEventButton as Button, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PlatformError};

slint::slint! {
    #[edition = "1.19"]
    import { NativeLinkArea, NativeLinks } from "../ui/native_link.slint";
    export { NativeLinks }
    export component LinkFixture inherits Window {
        width: 100px;
        height: 50px;
        in-out property <string> url: "https://example.org/a?x=1#here";
        in-out property <int> ordinary;
        in-out property <int> nested;
        NativeLinkArea {
            destination: root.url;
            activate => { root.ordinary += 1; }
        }
        TouchArea {
            x: 80px;
            width: 20px;
            clicked => { root.nested += 1; }
        }
    }
}

struct LinkPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for LinkPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn link_gestures_keep_the_clicked_target_and_dispatch_once() {
    let adapter = MinimalSoftwareWindow::new(Default::default());
    slint::platform::set_platform(Box::new(LinkPlatform(adapter.clone()))).unwrap();
    let ui = LinkFixture::new().unwrap();
    ui.show().unwrap();
    adapter.set_size(slint::PhysicalSize::new(100, 50));

    let requests = Rc::new(RefCell::new(Vec::new()));
    let recorded = requests.clone();
    ui.global::<NativeLinks>().on_open(move |url, web, menu| {
        recorded.borrow_mut().push((url.to_string(), web, menu));
    });

    let press = |button, x| {
        ui.window().dispatch_event(WindowEvent::PointerPressed {
            position: LogicalPosition::new(x, 12.0),
            button,
        })
    };
    let release = |button, x| {
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(x, 12.0),
            button,
        })
    };
    let first = ui.get_url().to_string();
    press(Button::Left, 10.0);
    release(Button::Left, 10.0);
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    press(Button::Left, 10.0);
    release(Button::Left, 10.0);
    press(Button::Left, 90.0);
    release(Button::Left, 90.0);
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    press(Button::Middle, 10.0);
    ui.set_url("simple://bokmarken".into());
    release(Button::Middle, 10.0);
    press(Button::Right, 10.0);
    release(Button::Right, 10.0);
    press(Button::Middle, 10.0);
    release(Button::Middle, 120.0);

    assert_eq!(ui.get_ordinary(), 1);
    assert_eq!(ui.get_nested(), 1);
    assert_eq!(
        *requests.borrow(),
        [
            (first.clone(), false, false),
            (first, false, false),
            ("simple://bokmarken".to_string(), false, true),
        ]
    );
}
