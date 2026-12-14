use std::io;
use std::path::Path;

use crate::paths::Paths;

fn read_trimmed(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

fn write_trimmed(path: &Path, value: &str) -> io::Result<()> {
    std::fs::write(path, value)
}

pub fn read_active(paths: &Paths) -> String {
    read_trimmed(&paths.active_portal)
}

pub fn write_active(paths: &Paths, portal: &str) -> io::Result<()> {
    write_trimmed(&paths.active_portal, portal)
}

pub fn read_active_gateway(paths: &Paths) -> String {
    read_trimmed(&paths.active_gateway)
}

pub fn write_active_gateway(paths: &Paths, gateway: Option<&str>) -> io::Result<()> {
    write_trimmed(&paths.active_gateway, gateway.unwrap_or(""))
}

pub fn clear_active(paths: &Paths) {
    for path in [&paths.active_portal, &paths.active_gateway] {
        let _ = std::fs::remove_file(path);
    }
}

const REMEMBERED_PER_PORTAL: usize = 5;

/// Gateways chosen per portal, most recent first; an empty entry stands for
/// Auto. One line per portal: `host = latest, previous, ...`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecentGateways(Vec<(String, Vec<String>)>);

impl RecentGateways {
    pub fn parse(text: &str) -> Self {
        let mut recent = Self::default();
        for line in text.lines() {
            let Some((host, gateways)) = line.split_once('=') else {
                continue;
            };
            let host = host.trim();
            let gateways: Vec<String> = gateways
                .split(',')
                .map(|gateway| gateway.trim().to_owned())
                .collect();
            match recent.0.iter_mut().find(|(known, _)| known == host) {
                Some(entry) => entry.1 = gateways,
                None => recent.0.push((host.to_owned(), gateways)),
            }
        }
        recent
    }

    pub fn last(&self, host: &str) -> &str {
        self.entries(host).first().map(String::as_str).unwrap_or("")
    }

    pub fn recent(&self, host: &str) -> impl Iterator<Item = &str> {
        self.entries(host)
            .iter()
            .map(String::as_str)
            .filter(|gateway| !gateway.is_empty())
    }

    pub fn record(&mut self, host: &str, gateway: &str) {
        let index = match self.0.iter().position(|(known, _)| known == host) {
            Some(index) => index,
            None => {
                self.0.push((host.to_owned(), Vec::new()));
                self.0.len() - 1
            }
        };
        let gateways = &mut self.0[index].1;
        gateways.retain(|known| known != gateway);
        gateways.insert(0, gateway.to_owned());
        gateways.truncate(REMEMBERED_PER_PORTAL);
    }

    pub fn render(&self) -> String {
        self.0
            .iter()
            .map(|(host, gateways)| format!("{host} = {}\n", gateways.join(", ")))
            .collect()
    }

    fn entries(&self, host: &str) -> &[String] {
        self.0
            .iter()
            .find(|(known, _)| known == host)
            .map(|(_, gateways)| gateways.as_slice())
            .unwrap_or(&[])
    }
}

pub fn read_recent_gateways(paths: &Paths) -> RecentGateways {
    std::fs::read_to_string(&paths.last_gateways)
        .map(|text| RecentGateways::parse(&text))
        .unwrap_or_default()
}

pub fn record_gateway(paths: &Paths, portal: &str, gateway: Option<&str>) -> io::Result<()> {
    let mut recent = read_recent_gateways(paths);
    recent.record(portal, gateway.unwrap_or(""));
    std::fs::write(&paths.last_gateways, recent.render())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn paths(name: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!("gp-tray-state-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::resolve(Some(PathBuf::from("/home/alex")), |key| match key {
            "XDG_CONFIG_HOME" => Some(dir.join("config")),
            "XDG_CACHE_HOME" => Some(dir.join("cache")),
            _ => None,
        });
        std::fs::create_dir_all(&paths.cache_dir).unwrap();
        paths
    }

    #[test]
    fn active_portal_round_trips_without_newline() {
        let paths = paths("active");
        assert_eq!(read_active(&paths), "");
        write_active(&paths, "portal.example.com").unwrap();
        assert_eq!(
            std::fs::read_to_string(&paths.active_portal).unwrap(),
            "portal.example.com"
        );
        assert_eq!(read_active(&paths), "portal.example.com");
        std::fs::write(&paths.active_portal, "  portal.example.com\n").unwrap();
        assert_eq!(read_active(&paths), "portal.example.com");
    }

    #[test]
    fn active_gateway_written_as_empty_string_for_auto() {
        let paths = paths("gateway");
        write_active_gateway(&paths, Some("EU-Frankfurt")).unwrap();
        assert_eq!(read_active_gateway(&paths), "EU-Frankfurt");
        write_active_gateway(&paths, None).unwrap();
        assert_eq!(std::fs::read_to_string(&paths.active_gateway).unwrap(), "");
        assert_eq!(read_active_gateway(&paths), "");
    }

    #[test]
    fn clear_active_removes_portal_and_gateway() {
        let paths = paths("clear");
        write_active(&paths, "portal.example.com").unwrap();
        write_active_gateway(&paths, Some("GW")).unwrap();
        clear_active(&paths);
        assert!(!paths.active_portal.exists());
        assert!(!paths.active_gateway.exists());
        clear_active(&paths);
    }

    #[test]
    fn legacy_single_gateway_lines_still_parse() {
        let parsed = RecentGateways::parse(
            "a.example.com = GW1\n\nb.example.com = \nbroken line\na.example.com = GW2\n",
        );
        assert_eq!(parsed.last("a.example.com"), "GW2");
        assert_eq!(parsed.last("b.example.com"), "");
        assert_eq!(parsed.recent("b.example.com").count(), 0);
        assert_eq!(parsed.last("absent.example.com"), "");
        assert_eq!(parsed.render(), "a.example.com = GW2\nb.example.com = \n");
    }

    #[test]
    fn recording_moves_the_gateway_to_the_front_and_keeps_auto_as_empty() {
        let mut recent = RecentGateways::default();
        for gateway in ["a", "b", "", "c", "a"] {
            recent.record("portal", gateway);
        }
        assert_eq!(recent.last("portal"), "a");
        assert_eq!(recent.recent("portal").collect::<Vec<_>>(), ["a", "c", "b"]);
        assert_eq!(recent.render(), "portal = a, c, , b\n");
        assert_eq!(RecentGateways::parse(&recent.render()), recent);
    }

    #[test]
    fn recording_forgets_the_oldest_beyond_five() {
        let mut recent = RecentGateways::default();
        for gateway in ["1", "2", "3", "4", "5", "6"] {
            recent.record("portal", gateway);
        }
        assert_eq!(
            recent.recent("portal").collect::<Vec<_>>(),
            ["6", "5", "4", "3", "2"]
        );
    }

    #[test]
    fn record_gateway_keeps_portal_order_and_appends_new() {
        let paths = paths("last");
        record_gateway(&paths, "a.example.com", Some("GW1")).unwrap();
        record_gateway(&paths, "b.example.com", None).unwrap();
        record_gateway(&paths, "a.example.com", Some("GW2")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&paths.last_gateways).unwrap(),
            "a.example.com = GW2, GW1\nb.example.com = \n"
        );
        assert_eq!(read_recent_gateways(&paths).last("a.example.com"), "GW2");
    }

    #[test]
    fn missing_files_read_as_empty() {
        let paths = paths("missing");
        assert_eq!(read_active(&paths), "");
        assert_eq!(read_active_gateway(&paths), "");
        assert_eq!(read_recent_gateways(&paths), RecentGateways::default());
    }
}
