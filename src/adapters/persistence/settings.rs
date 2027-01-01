//! Typed SQLite implementations of [`QuotaRepository`], [`SettingsRepository`], and [`ScheduleRepository`].

use rusqlite::{OptionalExtension, params};

use crate::application::{QuotaRepository, ScheduleRepository, SettingsRepository, UiPreferences};
use crate::domain::network::{ConnectionConfig, NetworkPolicy, validate_proxy_url};
use crate::domain::quota::{QueuePolicy, QuotaPolicy, QuotaTracker};
use crate::domain::schedule::{ScheduleRule, SeedingPolicy};

use super::SqliteStore;
use super::mappers::{TMDB_TOKEN_KEY, now_epoch_ms};

fn bool_flag(value: bool) -> &'static str {
    if value { "1" } else { "0" }
}

fn opt_positive_string(value: Option<u64>) -> String {
    value
        .filter(|&v| v > 0)
        .map(|v| v.to_string())
        .unwrap_or_default()
}

impl SqliteStore {
    fn get_bool_setting(&self, key: &str, default: bool) -> Result<bool, String> {
        let Some(value) = self.get_setting(key)? else {
            return Ok(default);
        };
        Ok(if default {
            value != "0" && !value.eq_ignore_ascii_case("false")
        } else {
            value == "1" || value.eq_ignore_ascii_case("true")
        })
    }

    fn get_parsed_setting<T: std::str::FromStr>(&self, key: &str, default: T) -> Result<T, String> {
        Ok(self
            .get_setting(key)?
            .and_then(|v| v.parse::<T>().ok())
            .unwrap_or(default))
    }

    fn get_opt_positive_u64(&self, key: &str) -> Result<Option<u64>, String> {
        Ok(self
            .get_setting(key)?
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v > 0))
    }

    fn get_nonempty_setting(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self
            .get_setting(key)?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()))
    }
}

impl QuotaRepository for SqliteStore {
    fn save_quota(&mut self, tracker: &QuotaTracker) -> Result<(), String> {
        let now = now_epoch_ms();
        let saved = self
            .conn
            .execute(
                "INSERT INTO quota_usage (
                    id, http_down_bytes, http_up_bytes, torrent_down_bytes, torrent_up_bytes, updated_at
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    http_down_bytes = excluded.http_down_bytes,
                    http_up_bytes = excluded.http_up_bytes,
                    torrent_down_bytes = excluded.torrent_down_bytes,
                    torrent_up_bytes = excluded.torrent_up_bytes,
                    updated_at = excluded.updated_at",
                params![
                    tracker.http_down_bytes as i64,
                    tracker.http_up_bytes as i64,
                    tracker.torrent_down_bytes as i64,
                    tracker.torrent_up_bytes as i64,
                    now,
                ],
            )
            .map_err(|err| format!("failed to save quota usage: {err}"))?;
        if saved != 1 {
            return Err(String::from("failed to save quota usage: no row written"));
        }
        Ok(())
    }

    fn load_quota(&self) -> Result<QuotaTracker, String> {
        self.conn
            .query_row(
                "SELECT http_down_bytes, http_up_bytes, torrent_down_bytes, torrent_up_bytes
                 FROM quota_usage WHERE id = 1",
                [],
                |row| {
                    Ok(QuotaTracker {
                        http_down_bytes: row.get::<_, i64>(0)?.max(0) as u64,
                        http_up_bytes: row.get::<_, i64>(1)?.max(0) as u64,
                        torrent_down_bytes: row.get::<_, i64>(2)?.max(0) as u64,
                        torrent_up_bytes: row.get::<_, i64>(3)?.max(0) as u64,
                    })
                },
            )
            .optional()
            .map(|opt| opt.unwrap_or_default())
            .map_err(|err| format!("failed to load quota usage: {err}"))
    }

    fn save_quota_policy(&mut self, policy: &QuotaPolicy) -> Result<(), String> {
        let monthly = opt_positive_string(policy.monthly_limit_bytes);
        let warning = policy.warning_percent.clamp(1, 100).to_string();
        self.set_settings(&[
            ("quota.monthly_limit_bytes", &monthly),
            ("quota.warning_percent", &warning),
            (
                "quota.auto_pause_on_limit",
                bool_flag(policy.auto_pause_on_limit),
            ),
        ])
    }

    fn load_quota_policy(&self) -> Result<QuotaPolicy, String> {
        let def = QuotaPolicy::default();
        Ok(QuotaPolicy {
            monthly_limit_bytes: self.get_opt_positive_u64("quota.monthly_limit_bytes")?,
            warning_percent: self
                .get_parsed_setting("quota.warning_percent", def.warning_percent)?
                .clamp(1, 100),
            auto_pause_on_limit: self.get_bool_setting("quota.auto_pause_on_limit", true)?,
        })
    }
}

impl SettingsRepository for SqliteStore {
    fn save_network_policy(&mut self, policy: &NetworkPolicy) -> Result<(), String> {
        self.set_settings(&[
            (
                "net.kill_switch_enabled",
                bool_flag(policy.kill_switch_enabled),
            ),
            (
                "net.required_interface",
                policy.required_interface.as_deref().unwrap_or(""),
            ),
            ("net.proxy_url", policy.proxy_url.as_deref().unwrap_or("")),
            (
                "net.disable_dht_on_proxy",
                bool_flag(policy.disable_dht_on_proxy),
            ),
        ])
    }

    fn load_network_policy(&self) -> Result<NetworkPolicy, String> {
        Ok(NetworkPolicy {
            kill_switch_enabled: self.get_bool_setting("net.kill_switch_enabled", false)?,
            required_interface: self.get_nonempty_setting("net.required_interface")?,
            proxy_url: self
                .get_setting("net.proxy_url")?
                .and_then(|raw| validate_proxy_url(&raw).ok()),
            disable_dht_on_proxy: self.get_bool_setting("net.disable_dht_on_proxy", true)?,
        })
    }

    fn save_tmdb_token(&mut self, token: Option<&str>) -> Result<(), String> {
        match token.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => self.credentials.set(TMDB_TOKEN_KEY, value),
            None => self.credentials.remove(TMDB_TOKEN_KEY),
        }
    }

    fn load_tmdb_token(&self) -> Result<Option<String>, String> {
        Ok(self
            .credentials
            .get(TMDB_TOKEN_KEY)?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()))
    }

    fn save_connection_config(&mut self, config: &ConnectionConfig) -> Result<(), String> {
        let cfg = config.normalized();
        let http_conns = cfg.http_connections.to_string();
        let listen_port = cfg.listen_port.to_string();
        let peer_limit = cfg.peer_limit.to_string();
        self.set_settings(&[
            ("conn.http_connections", &http_conns),
            ("conn.listen_port", &listen_port),
            ("conn.enable_upnp", bool_flag(cfg.enable_upnp)),
            ("conn.enable_utp", bool_flag(cfg.enable_utp)),
            ("conn.peer_limit", &peer_limit),
            (
                "conn.allow_upload_and_seeding",
                bool_flag(cfg.allow_upload_and_seeding),
            ),
        ])
    }

    fn load_connection_config(&self) -> Result<ConnectionConfig, String> {
        let def = ConnectionConfig::default();
        Ok(ConnectionConfig {
            http_connections: self
                .get_parsed_setting("conn.http_connections", def.http_connections)?,
            listen_port: self.get_parsed_setting("conn.listen_port", def.listen_port)?,
            enable_upnp: self.get_bool_setting("conn.enable_upnp", false)?,
            enable_utp: self.get_bool_setting("conn.enable_utp", true)?,
            peer_limit: self.get_parsed_setting("conn.peer_limit", def.peer_limit)?,
            allow_upload_and_seeding: self
                .get_bool_setting("conn.allow_upload_and_seeding", false)?,
        }
        .normalized())
    }

    fn save_queue_policy(&mut self, policy: QueuePolicy) -> Result<(), String> {
        let max_c = policy.max_concurrent().clamp(1, 16).to_string();
        self.set_settings(&[("queue.max_concurrent", &max_c)])
    }

    fn load_queue_policy(&self) -> Result<QueuePolicy, String> {
        let max_concurrent = self
            .get_parsed_setting(
                "queue.max_concurrent",
                QueuePolicy::default().max_concurrent(),
            )?
            .clamp(1, 16);
        Ok(QueuePolicy::new(max_concurrent))
    }

    fn save_seeding_policy(&mut self, policy: SeedingPolicy) -> Result<(), String> {
        let raw = match policy {
            SeedingPolicy::StopOnCompletion => "stop_on_completion",
            SeedingPolicy::SeedUntilStopped => "seed_until_stopped",
        };
        self.set_settings(&[("seeding.policy", raw)])
    }

    fn load_seeding_policy(&self) -> Result<SeedingPolicy, String> {
        Ok(match self.get_setting("seeding.policy")?.as_deref() {
            Some("stop_on_completion") => SeedingPolicy::StopOnCompletion,
            Some("seed_until_stopped") => SeedingPolicy::SeedUntilStopped,
            _ => SeedingPolicy::default(),
        })
    }

    fn save_ui_preferences(&mut self, prefs: &UiPreferences) -> Result<(), String> {
        let theme = if prefs.theme.eq_ignore_ascii_case("light") {
            "light"
        } else {
            "dark"
        };
        let dl_limit = opt_positive_string(prefs.download_limit_bps);
        let ul_limit = opt_positive_string(prefs.upload_limit_bps);
        self.set_settings(&[
            ("ui.theme", theme),
            ("ui.save_dir", prefs.save_dir.as_deref().unwrap_or("")),
            ("ui.auto_fetch_artwork", bool_flag(prefs.auto_fetch_artwork)),
            ("ui.download_limit_bps", &dl_limit),
            ("ui.upload_limit_bps", &ul_limit),
        ])
    }

    fn load_ui_preferences(&self) -> Result<UiPreferences, String> {
        let theme = match self.get_setting("ui.theme")?.as_deref() {
            Some(v) if v.eq_ignore_ascii_case("light") => String::from("light"),
            _ => String::from("dark"),
        };
        Ok(UiPreferences {
            theme,
            save_dir: self.get_nonempty_setting("ui.save_dir")?,
            auto_fetch_artwork: self.get_bool_setting("ui.auto_fetch_artwork", true)?,
            download_limit_bps: self.get_opt_positive_u64("ui.download_limit_bps")?,
            upload_limit_bps: self.get_opt_positive_u64("ui.upload_limit_bps")?,
        })
    }
}

impl ScheduleRepository for SqliteStore {
    fn save_schedule(&mut self, rule: &ScheduleRule) -> Result<u64, String> {
        SqliteStore::save_schedule(self, rule)
    }

    fn update_schedule_enabled(&mut self, id: u64, enabled: bool) -> Result<(), String> {
        let updated = self
            .conn
            .execute(
                "UPDATE schedules SET enabled = ?1 WHERE id = ?2",
                params![i64::from(enabled), id as i64],
            )
            .map_err(|err| format!("failed to update schedule {id}: {err}"))?;
        if updated != 1 {
            return Err(format!("failed to update schedule {id}: no row updated"));
        }
        Ok(())
    }

    fn load_schedules(&self) -> Result<Vec<ScheduleRule>, String> {
        SqliteStore::load_schedules(self)
    }

    fn delete_schedule(&mut self, id: u64) -> Result<(), String> {
        SqliteStore::delete_schedule(self, id)
    }
}
