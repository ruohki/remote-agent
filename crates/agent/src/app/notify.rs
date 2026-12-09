//! Native notifications for operator chat lines while the chat is not in front of the person
//! at the device: a toast on Windows, a Notification Center alert on macOS. Clicking it opens
//! the chat. Nothing steals keyboard focus; when no notification can be shown the caller falls
//! back to opening the chat window.

use protocol::channel::ChatParty;

/// What the person at the device can see of the chat right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatView {
    pub window_visible: bool,
    pub window_focused: bool,
    pub chat_screen: bool,
}

impl ChatView {
    /// The chat is open, on screen and has focus: new lines are seen as they arrive.
    pub fn in_view(self) -> bool {
        self.window_visible && self.window_focused && self.chat_screen
    }
}

/// Notify about a line only when it comes from the operator and the chat is not in view.
pub fn should_notify(from: ChatParty, view: ChatView) -> bool {
    matches!(from, ChatParty::Operator) && !view.in_view()
}

/// A session started: register with the OS / ask for permission ahead of the first message.
pub fn prepare() {
    imp::prepare();
}

/// Show a notification for a chat line. `false` when the platform could not show one.
pub fn chat(sender: &str, text: &str) -> bool {
    let title = if sender.trim().is_empty() {
        crate::branding::product_name()
    } else {
        sender.to_string()
    };
    imp::chat(&title, &shorten(text, 400))
}

/// The session ended: remove its notifications from Action Center / Notification Center.
pub fn clear() {
    imp::clear();
}

fn shorten(text: &str, max: usize) -> String {
    let t = text.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let mut s: String = t.chars().take(max).collect();
    s.push('…');
    s
}

#[cfg(target_os = "windows")]
mod imp {
    use super::super::{post, AppEvent};
    use parking_lot::Mutex;
    use std::collections::VecDeque;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

    /// Identity the toasts are shown under (name and icon registered per user below).
    const AUMID: &str = "RemoteAgent.Chat";

    /// Toasts stay alive until dismissed so their click handlers keep working.
    static SHOWN: Mutex<VecDeque<ToastNotification>> = Mutex::new(VecDeque::new());
    static REGISTERED: Mutex<Option<String>> = Mutex::new(None);

    pub fn prepare() {
        register();
    }

    /// Unpackaged apps need their AUMID in `HKCU\Software\Classes\AppUserModelId` (display
    /// name + icon) for toasts to show. Re-done when the branded product name changes.
    fn register() {
        let product = crate::branding::product_name();
        if REGISTERED.lock().as_deref() == Some(product.as_str()) {
            return;
        }
        let icon = std::env::var_os("LOCALAPPDATA").map(|d| {
            std::path::PathBuf::from(d)
                .join("RemoteAgent")
                .join("notification-icon.png")
        });
        if let Some(path) = &icon {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let png = crate::branding::encode_png(&crate::branding::app_icon(256));
            if let Err(e) = std::fs::write(path, png) {
                tracing::debug!("notification icon: {e}");
            }
        }
        let key = HSTRING::from(format!(r"Software\Classes\AppUserModelId\{AUMID}"));
        let mut hkey = HKEY::default();
        // SAFETY: plain registry calls with owned, NUL-terminated wide strings.
        unsafe {
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &key,
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
            .is_ok()
            {
                set_string(hkey, "DisplayName", &product);
                if let Some(path) = &icon {
                    set_string(hkey, "IconUri", &path.display().to_string());
                }
                let _ = RegCloseKey(hkey);
            }
            let _ = SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(AUMID));
        }
        *REGISTERED.lock() = Some(product);
    }

    /// # Safety
    /// `hkey` must be an open key with write access.
    unsafe fn set_string(hkey: HKEY, name: &str, value: &str) {
        let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2);
        let _ = RegSetValueExW(hkey, &HSTRING::from(name), None, REG_SZ, Some(bytes));
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    fn show(title: &str, body: &str) -> windows::core::Result<()> {
        register();
        let xml = format!(
            r#"<toast launch="chat" activationType="foreground"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual><audio src="ms-winsoundevent:Notification.IM"/></toast>"#,
            xml_escape(title),
            xml_escape(body)
        );
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        toast.Activated(&TypedEventHandler::new(|_, _| {
            post(AppEvent::Show { chat: true });
            Ok(())
        }))?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?.Show(&toast)?;
        let mut shown = SHOWN.lock();
        shown.push_back(toast);
        while shown.len() > 20 {
            shown.pop_front();
        }
        Ok(())
    }

    pub fn chat(title: &str, body: &str) -> bool {
        match show(title, body) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("chat notification: {e}");
                false
            }
        }
    }

    pub fn clear() {
        SHOWN.lock().clear();
        if let Ok(history) = ToastNotificationManager::History() {
            let _ = history.ClearWithId(&HSTRING::from(AUMID));
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::super::{post, AppEvent};
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{Bool, NSObject, ProtocolObject};
    use objc2::{define_class, msg_send, AllocAnyThread};
    use objc2_foundation::{NSBundle, NSError, NSObjectProtocol, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
        UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
        UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    static GRANTED: AtomicBool = AtomicBool::new(false);
    static ASKED: AtomicBool = AtomicBool::new(false);

    /// The delegate must stay alive while it is set (the center keeps a weak reference).
    struct DelegateHolder(#[allow(dead_code)] Retained<Delegate>);
    // SAFETY: the delegate has no state and its methods only post to the event loop.
    unsafe impl Send for DelegateHolder {}
    static DELEGATE: Mutex<Option<DelegateHolder>> = Mutex::new(None);

    define_class!(
        // SAFETY: NSObject subclass without ivars or Drop.
        #[unsafe(super(NSObject))]
        #[name = "RemoteAgentNotificationDelegate"]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl UNUserNotificationCenterDelegate for Delegate {
            // The agent app may be frontmost (another tab open): still show the banner.
            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                handler.call((UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List
                    | UNNotificationPresentationOptions::Sound,));
            }

            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive(
                &self,
                _center: &UNUserNotificationCenter,
                _response: &UNNotificationResponse,
                handler: &block2::DynBlock<dyn Fn()>,
            ) {
                post(AppEvent::Show { chat: true });
                handler.call(());
            }
        }
    );

    impl Delegate {
        fn new() -> Retained<Self> {
            let this = Self::alloc().set_ivars(());
            // SAFETY: plain NSObject init on a freshly allocated instance.
            unsafe { msg_send![super(this), init] }
        }
    }

    /// Notification Center needs a real app bundle (the baked `.app`); a bare binary would throw.
    fn available() -> bool {
        let bundle = NSBundle::mainBundle();
        bundle.bundleIdentifier().is_some() && bundle.bundlePath().to_string().ends_with(".app")
    }

    pub fn prepare() {
        if !available() || ASKED.swap(true, Ordering::SeqCst) {
            return;
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let delegate = Delegate::new();
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        *DELEGATE.lock() = Some(DelegateHolder(delegate));
        let done = RcBlock::new(|granted: Bool, _error: *mut NSError| {
            GRANTED.store(granted.as_bool(), Ordering::SeqCst);
            if !granted.as_bool() {
                tracing::info!("chat notifications not allowed; new messages open the chat window");
            }
        });
        center.requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &done,
        );
    }

    pub fn chat(title: &str, body: &str) -> bool {
        if !available() {
            return false;
        }
        prepare();
        if !GRANTED.load(Ordering::SeqCst) {
            return false;
        }
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        let id = NSString::from_str(&uuid::Uuid::new_v4().to_string());
        let request =
            UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
        UNUserNotificationCenter::currentNotificationCenter()
            .addNotificationRequest_withCompletionHandler(&request, None);
        true
    }

    pub fn clear() {
        if available() {
            UNUserNotificationCenter::currentNotificationCenter().removeAllDeliveredNotifications();
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    pub fn prepare() {}
    pub fn chat(_title: &str, _body: &str) -> bool {
        false
    }
    pub fn clear() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(visible: bool, focused: bool, chat: bool) -> ChatView {
        ChatView {
            window_visible: visible,
            window_focused: focused,
            chat_screen: chat,
        }
    }

    #[test]
    fn only_operator_lines_outside_the_focused_chat_notify() {
        assert!(!should_notify(ChatParty::Operator, view(true, true, true)));
        assert!(should_notify(ChatParty::Operator, view(true, true, false))); // another tab
        assert!(should_notify(ChatParty::Operator, view(true, false, true))); // behind other windows
        assert!(should_notify(
            ChatParty::Operator,
            view(false, false, false)
        )); // tray only
        assert!(!should_notify(ChatParty::Device, view(false, false, false))); // own lines
    }

    #[test]
    fn long_messages_are_shortened() {
        assert_eq!(shorten("  hi  ", 10), "hi");
        assert_eq!(shorten("abcdefghij", 5), "abcde…");
    }
}
