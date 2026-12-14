use std::collections::HashSet;
use std::path::Path;

use ksni::menu::{MenuItem, StandardItem, SubMenu};
use ksni::{Category, Tray};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::config::PortalConfig;
use crate::engine::VpnState;
use crate::gateways::{self, FetchedGateways};
use crate::paths::Paths;
use crate::state_files::{self, RecentGateways};

const ICON_CONNECTED: &str = "gp-tray-connected";
const ICON_CONNECTING: &str = "gp-tray-connecting";
const ICON_DISCONNECTED: &str = "gp-tray-disconnected";

const AUTO_GATEWAY_LABEL: &str = "Auto (portal priority)";
const RECENT_GATEWAYS_SHOWN: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCommand {
    Connect {
        portal: String,
        gateway: Option<String>,
    },
    FetchGateways {
        portal: String,
    },
    Disconnect,
    OpenLog,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Connected,
    Connecting,
    Disconnected,
}

/// The three looks the tray has, derived from the four engine states.
#[derive(Debug, Clone)]
struct View {
    state: VpnState,
    active_portal: String,
    active_gateway: String,
    recent_gateways: RecentGateways,
    fetched_gateways: FetchedGateways,
    fetching: HashSet<String>,
    config: PortalConfig,
}

impl View {
    fn read(
        state: VpnState,
        config: PortalConfig,
        fetching: HashSet<String>,
        paths: &Paths,
    ) -> Self {
        Self {
            state,
            active_portal: state_files::read_active(paths),
            active_gateway: state_files::read_active_gateway(paths),
            recent_gateways: state_files::read_recent_gateways(paths),
            fetched_gateways: gateways::read(paths),
            fetching,
            config,
        }
    }

    fn phase(&self) -> Phase {
        match self.state {
            VpnState::Connected => Phase::Connected,
            VpnState::Disconnected => Phase::Disconnected,
            VpnState::Authenticating | VpnState::TunnelStarting => Phase::Connecting,
        }
    }

    fn icon_name(&self) -> &'static str {
        match self.phase() {
            Phase::Connected => ICON_CONNECTED,
            Phase::Connecting => ICON_CONNECTING,
            Phase::Disconnected => ICON_DISCONNECTED,
        }
    }

    fn active_name(&self) -> String {
        self.config.friendly(&self.active_portal)
    }

    fn gateway_suffix(&self) -> String {
        if self.active_gateway.is_empty() {
            String::new()
        } else {
            format!(
                " ({})",
                self.fetched_gateways
                    .display_name(&self.active_portal, &self.active_gateway)
            )
        }
    }

    fn title(&self) -> String {
        match self.phase() {
            Phase::Connected => format!(
                "GlobalProtect — Connected {}{}",
                self.active_name(),
                self.gateway_suffix()
            )
            .trim()
            .to_owned(),
            Phase::Connecting => "GlobalProtect — Connecting".to_owned(),
            Phase::Disconnected => "GlobalProtect — Disconnected".to_owned(),
        }
    }

    fn status_label(&self) -> String {
        let name = self.active_name();
        let fallback = |default: &str| {
            if name.is_empty() {
                default.to_owned()
            } else {
                name.clone()
            }
        };
        match self.phase() {
            Phase::Connected => format!(
                "●  Connected:  {}{}",
                fallback("GlobalProtect"),
                self.gateway_suffix()
            ),
            Phase::Connecting => {
                format!("…  Connecting:  {}{}", fallback("…"), self.gateway_suffix())
            }
            Phase::Disconnected => "○  Disconnected".to_owned(),
        }
    }

    fn on_this_portal(&self, host: &str) -> bool {
        self.phase() != Phase::Disconnected && host == self.active_portal
    }

    fn portal_label(&self, host: &str, name: &str) -> String {
        if self.on_this_portal(host) {
            let verb = match self.phase() {
                Phase::Connected => "✓ Connected",
                _ => "…  Connecting",
            };
            format!("{verb} — {name}")
        } else if self.phase() != Phase::Disconnected {
            format!("⇄ Switch to — {name}")
        } else {
            format!("Connect — {name}")
        }
    }

    fn gateway_mark(&self, host: &str) -> &str {
        if self.on_this_portal(host) {
            &self.active_gateway
        } else {
            self.recent_gateways.last(host)
        }
    }

    fn gateway_label(&self, host: &str, gateway: Option<&str>) -> String {
        let base = match gateway {
            Some(gateway) => self.fetched_gateways.display_name(host, gateway),
            None => AUTO_GATEWAY_LABEL,
        };
        if gateway.unwrap_or("") == self.gateway_mark(host) {
            format!("✓ {base}")
        } else {
            base.to_owned()
        }
    }

    fn gateway_enabled(&self, host: &str, gateway: Option<&str>) -> bool {
        !(self.on_this_portal(host) && gateway.unwrap_or("") == self.gateway_mark(host))
    }

    fn recent_gateways(&self, host: &str) -> Vec<&str> {
        self.recent_gateways
            .recent(host)
            .take(RECENT_GATEWAYS_SHOWN)
            .collect()
    }

    fn fetching(&self, host: &str) -> bool {
        self.fetching.contains(host)
    }

    fn fetch_label(&self, host: &str) -> &'static str {
        if self.fetching(host) {
            "Fetching gateways…"
        } else {
            "Fetch gateways…"
        }
    }

    fn disconnect_enabled(&self) -> bool {
        self.phase() != Phase::Disconnected
    }
}

pub struct TrayApp {
    state: VpnState,
    config: PortalConfig,
    paths: Paths,
    icon_theme_path: String,
    fetching: HashSet<String>,
    commands: UnboundedSender<TrayCommand>,
}

impl TrayApp {
    pub fn new(
        state: VpnState,
        config: PortalConfig,
        paths: Paths,
        icon_theme_path: String,
    ) -> (Self, UnboundedReceiver<TrayCommand>) {
        let (commands, receiver) = unbounded_channel();
        (
            Self {
                state,
                config,
                paths,
                icon_theme_path,
                fetching: HashSet::new(),
                commands,
            },
            receiver,
        )
    }

    pub fn set_state(&mut self, state: VpnState) {
        self.state = state;
    }

    /// Returns false when a fetch for this portal is already running.
    pub fn start_fetching(&mut self, portal: &str) -> bool {
        self.fetching.insert(portal.to_owned())
    }

    pub fn finish_fetching(&mut self, portal: &str) {
        self.fetching.remove(portal);
    }

    fn view(&self) -> View {
        View::read(
            self.state,
            self.config.clone(),
            self.fetching.clone(),
            &self.paths,
        )
    }
}

pub fn icon_theme_path(exe: &Path) -> String {
    let dir = Paths::icon_fallback_dir(exe);
    if dir.is_dir() {
        dir.to_string_lossy().into_owned()
    } else {
        String::new()
    }
}

impl Tray for TrayApp {
    fn id(&self) -> String {
        "gp-tray".to_owned()
    }

    fn category(&self) -> Category {
        Category::SystemServices
    }

    fn title(&self) -> String {
        self.view().title()
    }

    fn icon_name(&self) -> String {
        self.view().icon_name().to_owned()
    }

    fn icon_theme_path(&self) -> String {
        self.icon_theme_path.clone()
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let view = self.view();
        let mut items = vec![
            MenuItem::Standard(StandardItem {
                label: view.status_label(),
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Separator,
        ];

        for portal in view.config.portals() {
            items.push(MenuItem::SubMenu(SubMenu {
                label: view.portal_label(&portal.host, &portal.name),
                submenu: self.portal_menu(&view, &portal.host),
                ..Default::default()
            }));
        }

        let commands = self.commands.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Disconnect".to_owned(),
            enabled: view.disconnect_enabled(),
            activate: Box::new(move |_| {
                let _ = commands.send(TrayCommand::Disconnect);
            }),
            ..Default::default()
        }));
        items.push(MenuItem::Separator);

        let commands = self.commands.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "View connect log".to_owned(),
            activate: Box::new(move |_| {
                let _ = commands.send(TrayCommand::OpenLog);
            }),
            ..Default::default()
        }));
        let commands = self.commands.clone();
        items.push(MenuItem::Standard(StandardItem {
            label: "Quit tray".to_owned(),
            activate: Box::new(move |_| {
                let _ = commands.send(TrayCommand::Quit);
            }),
            ..Default::default()
        }));
        items
    }
}

impl TrayApp {
    fn gateway_item(&self, view: &View, host: &str, gateway: Option<&str>) -> MenuItem<Self> {
        connect_item(
            &self.commands,
            view.gateway_label(host, gateway),
            view.gateway_enabled(host, gateway),
            host,
            gateway.map(str::to_owned),
        )
    }

    fn portal_menu(&self, view: &View, host: &str) -> Vec<MenuItem<Self>> {
        let mut submenu = vec![self.gateway_item(view, host, None)];
        for gateway in view.recent_gateways(host) {
            submenu.push(self.gateway_item(view, host, Some(gateway)));
        }

        let fetched = view.fetched_gateways.for_portal(host);
        if !fetched.is_empty() {
            submenu.push(MenuItem::SubMenu(SubMenu {
                label: "All gateways".to_owned(),
                submenu: fetched
                    .iter()
                    .map(|gateway| self.gateway_item(view, host, Some(&gateway.address)))
                    .collect(),
                ..Default::default()
            }));
        }

        let commands = self.commands.clone();
        let portal = host.to_owned();
        submenu.push(MenuItem::Standard(StandardItem {
            label: view.fetch_label(host).to_owned(),
            enabled: !view.fetching(host),
            activate: Box::new(move |_| {
                let _ = commands.send(TrayCommand::FetchGateways {
                    portal: portal.clone(),
                });
            }),
            ..Default::default()
        }));
        submenu
    }
}

fn connect_item(
    commands: &UnboundedSender<TrayCommand>,
    label: String,
    enabled: bool,
    host: &str,
    gateway: Option<String>,
) -> MenuItem<TrayApp> {
    let commands = commands.clone();
    let portal = host.to_owned();
    MenuItem::Standard(StandardItem {
        label,
        enabled,
        activate: Box::new(move |_| {
            let _ = commands.send(TrayCommand::Connect {
                portal: portal.clone(),
                gateway: gateway.clone(),
            });
        }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Portal;
    use crate::gateways::Gateway;

    fn portal(name: &str, host: &str) -> Portal {
        Portal {
            name: name.to_owned(),
            host: host.to_owned(),
        }
    }

    fn make_view(
        state: VpnState,
        active_portal: &str,
        active_gateway: &str,
        recent: &[(&str, &str)],
    ) -> View {
        let mut recent_gateways = RecentGateways::default();
        for (host, gateway) in recent {
            recent_gateways.record(host, gateway);
        }
        let mut fetched_gateways = FetchedGateways::default();
        fetched_gateways.replace(
            "portal.example.com",
            vec![
                Gateway {
                    label: "Frankfurt".to_owned(),
                    address: "fra.gw.example.com".to_owned(),
                },
                Gateway {
                    label: "US East".to_owned(),
                    address: "use.gw.example.com".to_owned(),
                },
            ],
        );
        View {
            state,
            active_portal: active_portal.to_owned(),
            active_gateway: active_gateway.to_owned(),
            recent_gateways,
            fetched_gateways,
            fetching: HashSet::new(),
            config: PortalConfig::new(vec![
                portal("Work VPN", "portal.example.com"),
                portal("Secondary", "vpn2.example.com"),
            ]),
        }
    }

    #[test]
    fn disconnected_shows_connect_labels() {
        let view = make_view(VpnState::Disconnected, "", "", &[]);
        assert_eq!(view.title(), "GlobalProtect — Disconnected");
        assert_eq!(view.status_label(), "○  Disconnected");
        assert_eq!(view.icon_name(), ICON_DISCONNECTED);
        assert_eq!(
            view.portal_label("portal.example.com", "Work VPN"),
            "Connect — Work VPN"
        );
        assert!(!view.disconnect_enabled());
        assert_eq!(
            view.gateway_label("portal.example.com", None),
            "✓ Auto (portal priority)"
        );
        assert!(view.gateway_enabled("portal.example.com", None));
    }

    #[test]
    fn connected_marks_the_portal_and_gateway_by_its_fetched_name() {
        let view = make_view(
            VpnState::Connected,
            "portal.example.com",
            "fra.gw.example.com",
            &[],
        );
        assert_eq!(
            view.title(),
            "GlobalProtect — Connected Work VPN (Frankfurt)"
        );
        assert_eq!(view.status_label(), "●  Connected:  Work VPN (Frankfurt)");
        assert_eq!(view.icon_name(), ICON_CONNECTED);
        assert_eq!(
            view.portal_label("portal.example.com", "Work VPN"),
            "✓ Connected — Work VPN"
        );
        assert_eq!(
            view.portal_label("vpn2.example.com", "Secondary"),
            "⇄ Switch to — Secondary"
        );
        assert_eq!(
            view.gateway_label("portal.example.com", None),
            "Auto (portal priority)"
        );
        assert_eq!(
            view.gateway_label("portal.example.com", Some("fra.gw.example.com")),
            "✓ Frankfurt"
        );
        assert!(view.gateway_enabled("portal.example.com", None));
        assert!(!view.gateway_enabled("portal.example.com", Some("fra.gw.example.com")));
        assert!(view.disconnect_enabled());
    }

    #[test]
    fn unknown_gateways_show_as_stored() {
        let view = make_view(VpnState::Connected, "portal.example.com", "EU Gateway", &[]);
        assert_eq!(view.status_label(), "●  Connected:  Work VPN (EU Gateway)");
        assert_eq!(
            view.gateway_label("portal.example.com", Some("EU Gateway")),
            "✓ EU Gateway"
        );
    }

    #[test]
    fn connecting_uses_the_connecting_phase() {
        for state in [VpnState::Authenticating, VpnState::TunnelStarting] {
            let view = make_view(state, "portal.example.com", "", &[]);
            assert_eq!(view.title(), "GlobalProtect — Connecting");
            assert_eq!(view.icon_name(), ICON_CONNECTING);
            assert_eq!(
                view.portal_label("portal.example.com", "Work VPN"),
                "…  Connecting — Work VPN"
            );
            assert_eq!(view.status_label(), "…  Connecting:  Work VPN");
            assert!(view.disconnect_enabled());
        }
    }

    #[test]
    fn no_active_portal_falls_back_to_placeholders() {
        let view = make_view(VpnState::Connected, "", "", &[]);
        assert_eq!(view.title(), "GlobalProtect — Connected");
        assert_eq!(view.status_label(), "●  Connected:  GlobalProtect");
        let view = make_view(VpnState::Authenticating, "", "", &[]);
        assert_eq!(view.status_label(), "…  Connecting:  …");
    }

    #[test]
    fn remembered_gateway_is_marked_when_not_connected_to_that_portal() {
        let view = make_view(
            VpnState::Connected,
            "portal.example.com",
            "fra.gw.example.com",
            &[
                ("vpn2.example.com", ""),
                ("portal.example.com", "use.gw.example.com"),
            ],
        );
        assert_eq!(
            view.gateway_label("vpn2.example.com", None),
            "✓ Auto (portal priority)"
        );
        assert!(view.gateway_enabled("vpn2.example.com", None));
    }

    #[test]
    fn gateway_marks_follow_the_active_gateway_while_connected() {
        let view = make_view(
            VpnState::Connected,
            "portal.example.com",
            "fra.gw.example.com",
            &[("portal.example.com", "use.gw.example.com")],
        );
        assert_eq!(
            view.gateway_label("portal.example.com", Some("use.gw.example.com")),
            "US East"
        );
        assert!(view.gateway_enabled("portal.example.com", Some("use.gw.example.com")));
    }

    #[test]
    fn shows_at_most_four_recent_gateways_without_auto() {
        let view = make_view(
            VpnState::Disconnected,
            "",
            "",
            &[
                ("portal.example.com", "a"),
                ("portal.example.com", "b"),
                ("portal.example.com", ""),
                ("portal.example.com", "c"),
                ("portal.example.com", "d"),
                ("portal.example.com", "e"),
            ],
        );
        assert_eq!(
            view.recent_gateways("portal.example.com"),
            ["e", "d", "c", "b"]
        );
        assert!(view.recent_gateways("vpn2.example.com").is_empty());
    }

    #[test]
    fn fetch_item_reflects_a_running_fetch() {
        let mut view = make_view(VpnState::Disconnected, "", "", &[]);
        assert_eq!(view.fetch_label("portal.example.com"), "Fetch gateways…");
        view.fetching.insert("portal.example.com".to_owned());
        assert_eq!(view.fetch_label("portal.example.com"), "Fetching gateways…");
        assert!(view.fetching("portal.example.com"));
        assert!(!view.fetching("vpn2.example.com"));
    }

    #[test]
    fn start_fetching_refuses_a_second_fetch_for_the_same_portal() {
        let (mut app, _commands) = TrayApp::new(
            VpnState::Disconnected,
            PortalConfig::new(vec![]),
            Paths::resolve(None, |_| None),
            String::new(),
        );
        assert!(app.start_fetching("portal.example.com"));
        assert!(!app.start_fetching("portal.example.com"));
        app.finish_fetching("portal.example.com");
        assert!(app.start_fetching("portal.example.com"));
    }

    #[test]
    fn empty_icon_theme_path_outside_the_repo() {
        assert_eq!(icon_theme_path(Path::new("/nonexistent/gp-tray")), "");
    }
}
