use anyhow::Context;
use tray_icon::{
    menu::{Menu, MenuEvent, MenuId, MenuItem},
    Icon, TrayIcon, TrayIconBuilder,
};
use winreg::{
    enums::{HKEY_CURRENT_USER, KEY_SET_VALUE},
    RegKey,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    ToggleMonitoring,
    Exit,
}

pub struct TrayController {
    _icon: TrayIcon,
    open_id: MenuId,
    monitoring_id: MenuId,
    exit_id: MenuId,
}

impl TrayController {
    pub fn new(rgba: Vec<u8>, width: u32, height: u32) -> anyhow::Result<Self> {
        let menu = Menu::new();
        let open = MenuItem::new("Open Storage Insight", true, None);
        let monitoring = MenuItem::new("Start/Stop monitoring", true, None);
        let exit = MenuItem::new("Exit", true, None);
        menu.append_items(&[&open, &monitoring, &exit])
            .context("could not create tray context menu")?;

        let icon = TrayIconBuilder::new()
            .with_tooltip("Storage Insight 2.0")
            .with_icon(Icon::from_rgba(rgba, width, height)?)
            .with_menu(Box::new(menu))
            .build()
            .context("could not create system tray icon")?;

        Ok(Self {
            _icon: icon,
            open_id: open.id().clone(),
            monitoring_id: monitoring.id().clone(),
            exit_id: exit.id().clone(),
        })
    }

    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let receiver = MenuEvent::receiver();
        let mut actions = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            if event.id == self.open_id {
                actions.push(TrayAction::Open);
            } else if event.id == self.monitoring_id {
                actions.push(TrayAction::ToggleMonitoring);
            } else if event.id == self.exit_id {
                actions.push(TrayAction::Exit);
            }
        }
        actions
    }
}

pub fn set_auto_start_with_windows(enabled: bool) -> anyhow::Result<()> {
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "Storage Insight";
    let current_user = RegKey::predef(HKEY_CURRENT_USER);

    if enabled {
        let executable =
            std::env::current_exe().context("could not determine application executable path")?;
        let (run_key, _) = current_user
            .create_subkey(RUN_KEY)
            .context("could not open the Windows startup registry key")?;
        let command = format!("\"{}\"", executable.display());
        run_key
            .set_value(VALUE_NAME, &command)
            .context("could not register Storage Insight to start with Windows")?;
    } else {
        match current_user.open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE) {
            Ok(run_key) => match run_key.delete_value(VALUE_NAME) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).context("could not remove Storage Insight from startup");
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).context("could not open the Windows startup registry key");
            }
        }
    }

    Ok(())
}
