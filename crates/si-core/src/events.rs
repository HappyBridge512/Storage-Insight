#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    NavigationChanged(NavigationPage),
    ScanRequested(String),
    ScanCancelled,
    DatabaseInitialized,
    ConfigurationChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationPage {
    Dashboard,
    StorageAnalyzer,
    DriveHealth,
    Performance,
    FileIntelligence,
    Alerts,
    Reports,
    Settings,
}
