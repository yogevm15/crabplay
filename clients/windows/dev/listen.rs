//! Prints what the window with a handle tells screen readers to say:
//! `crabplay-windows-listen <handle>`. `try.ps1` checks it; .NET cannot.

#![cfg_attr(not(windows), allow(unused))]

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() -> windows_core::Result<()> {
    listener::run()
}

#[cfg(windows)]
mod listener {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation8, IUIAutomation5, IUIAutomationElement,
        IUIAutomationNotificationEventHandler, IUIAutomationNotificationEventHandler_Impl,
        NotificationKind, NotificationProcessing, TreeScope_Subtree,
    };
    use windows_core::{implement, Ref, Result, BSTR};

    #[implement(IUIAutomationNotificationEventHandler)]
    struct Printer;

    impl IUIAutomationNotificationEventHandler_Impl for Printer_Impl {
        fn HandleNotificationEvent(
            &self,
            _: Ref<IUIAutomationElement>,
            _: NotificationKind,
            _: NotificationProcessing,
            text: &BSTR,
            _: &BSTR,
        ) -> Result<()> {
            println!("{}", String::from_utf16_lossy(text));
            Ok(())
        }
    }

    pub fn run() -> Result<()> {
        let handle: isize = std::env::args()
            .nth(1)
            .and_then(|a| a.parse().ok())
            .expect("the handle of a window");
        // SAFETY: COM is set up for this thread, and stays so.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let automation: IUIAutomation5 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            let window = automation.ElementFromHandle(HWND(handle as *mut _))?;
            let printer: IUIAutomationNotificationEventHandler = Printer.into();
            automation.AddNotificationEventHandler(&window, TreeScope_Subtree, None, &printer)?;
            let root = automation.GetRootElement()?;
            let other: IUIAutomationNotificationEventHandler = Printer.into();
            automation.AddNotificationEventHandler(&root, TreeScope_Subtree, None, &other)?;
        }
        println!("Listening");
        loop {
            std::thread::park();
        }
    }
}
