//! What the admin panel asks of the game. Everything here runs on the loop thread, posted by the HTTP thread.

use muo_content::accounting::{self, security::PasswordProtectionAlgorithm};
use muo_data::DataDirectories;
use muo_data::tile_matrix::TileMatrixOptions;
use muo_primitives::MessageType;
use muo_primitives::{DateTime, Serial, TimeSpan};
use muo_server::World;
use muo_server::commands::CommandSystem;
use muo_server::iaccount::AccountId;
use muo_server::ids::{EntityId, MobileId};
use muo_server::mobile::{AccessLevel, Mobile};
use muo_server::target::Targeted;
use serde_json::{Value, json};

/// The account a session belongs to and the character it acts as.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Staff {
    pub account: AccountId,
    pub character: MobileId,
}

pub struct LoginInfo {
    pub account: AccountId,
    pub username: String,
    pub algorithm: PasswordProtectionAlgorithm,
    pub stored: String,
    /// The account's characters at Counselor or above: (mobile, name, level).
    pub characters: Vec<(MobileId, String, AccessLevel)>,
}

/// What the password check needs, read on the loop so the hash itself can run on the HTTP thread.
pub fn login_info(w: &mut World, username: &str) -> Option<LoginInfo> {
    let id = accounting::get_account(w, username)?;
    if accounting::is_banned(w, id) {
        return None;
    }
    let characters = accounting::mobiles(w, id)
        .into_iter()
        .filter_map(|m| {
            let mm = w.mobile(m).filter(|mm| !mm.deleted)?;
            (mm.access_level >= AccessLevel::Counselor).then(|| (m, name(mm), mm.access_level))
        })
        .collect();
    let a = accounting::account(w, id)?;
    Some(LoginInfo {
        account: id,
        username: a.username.clone(),
        algorithm: a.password_algorithm,
        stored: a.password.clone()?,
        characters,
    })
}

/// The acting character's current level, or `None` when the session must end: the character was deleted, moved
/// to another account or dropped below Counselor, or the account was banned.
pub fn staff_level(w: &mut World, s: Staff) -> Option<AccessLevel> {
    let m = w.mobile(s.character).filter(|m| !m.deleted)?;
    let level = m.access_level;
    if m.account != Some(s.account) || level < AccessLevel::Counselor {
        return None;
    }
    (!accounting::is_banned(w, s.account)).then_some(level)
}

fn name(m: &Mobile) -> String {
    m.name.clone().unwrap_or_default()
}

fn online_players(w: &World) -> impl Iterator<Item = (MobileId, &Mobile)> {
    w.mobiles
        .iter()
        .filter(|(_, m)| m.player && !m.deleted && m.net_state.is_some())
        .map(|(id, m)| (*id, m))
}

/// In game, hidden staff above the viewer's level can't be seen.
fn visible(viewer: AccessLevel, m: &Mobile) -> bool {
    !m.hidden || m.access_level <= viewer
}

fn map_name(w: &World, m: &Mobile) -> String {
    m.map
        .and_then(|id| w.maps.get(id))
        .map_or_else(String::new, |map| map.name().to_owned())
}

pub fn status(w: &World) -> Value {
    let mut counts = std::collections::HashMap::<u8, usize>::new();
    for (_, m) in online_players(w) {
        if let Some(id) = m.map {
            *counts.entry(id.0).or_default() += 1;
        }
    }
    // The main facets always, instanced copies (Practice, Hideouts) only while someone is on them.
    let maps: Vec<Value> = w
        .maps
        .map_values()
        .into_iter()
        .filter_map(|id| w.maps.get(id))
        .filter(|m| !m.is_internal() && (m.map_index <= 5 || counts.contains_key(&m.id().0)))
        .map(|m| {
            json!({
                "index": m.id().0,
                "name": m.name(),
                "width": m.width,
                "height": m.height,
                "players": counts.get(&m.id().0).copied().unwrap_or(0),
            })
        })
        .collect();
    let last_save = (w.save_start_time != DateTime::MIN)
        .then(|| (w.now - w.save_start_time).total_seconds() as i64);
    json!({
        "online": counts.values().sum::<usize>(),
        "uptime_s": w.core.uptime(w.tick_count) / 1000,
        "last_save_s": last_save,
        "maps": maps,
    })
}

pub fn players(w: &World, viewer: AccessLevel) -> Value {
    // In game a mobile's Account is readable from GameMaster up.
    let show_account = viewer >= AccessLevel::GameMaster;
    let list: Vec<Value> = online_players(w)
        .filter(|(_, m)| visible(viewer, m))
        .map(|(id, m)| {
            let account = m
                .account
                .filter(|_| show_account)
                .and_then(|a| accounting::account(w, a))
                .map(|a| a.username.clone());
            let region = w
                .region(m.region)
                .and_then(|r| r.name.clone())
                .unwrap_or_default();
            json!({
                "serial": id.0.value(),
                "name": name(m),
                "account": account,
                "level": format!("{:?}", m.access_level),
                "map": m.map.map(|id| id.0),
                "map_name": map_name(w, m),
                "x": m.location.x,
                "y": m.location.y,
                "z": m.location.z,
                "region": region,
                "squelched": m.squelched,
                "jailed": muo_content::jail::is_player_jailed(w, id),
            })
        })
        .collect();
    Value::Array(list)
}

pub fn pages(w: &World) -> Value {
    let now = w.now;
    let list: Vec<Value> = muo_engines::help::list(w)
        .into_iter()
        .map(|e| {
            json!({
                "id": e.id,
                "sender": e.sender.0.value(),
                "sender_name": w.mobile(e.sender).map(name).unwrap_or_default(),
                "type": format!("{:?}", e.ty),
                "message": e.message,
                "age_s": (now - e.sent).total_seconds() as i64,
                "x": e.page_location.x,
                "y": e.page_location.y,
                "map": e.page_map.map(|id| id.0),
            })
        })
        .collect();
    Value::Array(list)
}

/// What a background thread needs to draw a map's overview image without touching the world.
pub struct MapSource {
    pub dirs: DataDirectories,
    pub options: TileMatrixOptions,
    pub file_index: i32,
    pub map_id: i32,
    pub width: i32,
    pub height: i32,
}

pub fn map_source(w: &World, index: u8) -> Option<MapSource> {
    let m = w.maps.get(muo_server::map::MapId(index))?;
    let src = w.maps.tile_source.as_ref()?;
    Some(MapSource {
        dirs: src.dirs.clone(),
        options: src.options,
        file_index: m.file_index(),
        map_id: m.map_id,
        width: m.width,
        height: m.height,
    })
}

/// The level a registered command needs; a command that isn't registered is refused.
fn command_level(w: &mut World, name: &str) -> AccessLevel {
    use muo_primitives::dotnet::IgnoreCase as _;
    w.resources
        .get_mut::<CommandSystem>()
        .entries
        .get(&name.ic_key())
        .map_or(AccessLevel::Owner, |e| e.access_level)
}

fn require(w: &mut World, level: AccessLevel, command: &str) -> Result<(), String> {
    if level < command_level(w, command) {
        return Err("You do not have access to that command.".into());
    }
    Ok(())
}

fn text_arg(req: &Value, key: &str) -> Result<String, String> {
    let s = req[key].as_str().map(str::trim).unwrap_or_default();
    if s.is_empty() {
        return Err(format!("'{key}' is required."));
    }
    Ok(s.to_owned())
}

/// The target of an action: an online player the viewer can see.
fn target(w: &World, req: &Value, viewer: AccessLevel) -> Result<MobileId, String> {
    let serial = req["serial"].as_u64().and_then(|s| u32::try_from(s).ok());
    let id = serial.map(|s| MobileId(Serial::new(s)));
    id.filter(|id| {
        w.mobile(*id)
            .is_some_and(|m| m.player && !m.deleted && visible(viewer, m))
    })
    .ok_or_else(|| "That player was not found.".to_owned())
}

fn joined(r: Result<Vec<String>, Vec<String>>) -> Result<String, String> {
    let text = |v: Vec<String>| {
        if v.is_empty() {
            "Nothing happened.".to_owned()
        } else {
            v.join(" ")
        }
    };
    r.map(text).map_err(text)
}

/// Runs one panel action as `s`'s character, with the level its in-game command needs. `Ok`/`Err` hold the
/// message the panel shows.
pub fn act(w: &mut World, s: Staff, level: AccessLevel, req: &Value) -> Result<String, String> {
    use muo_commands::generic::implementors::run_direct;
    let from = s.character;
    let on = |t: MobileId| Targeted::Entity(EntityId::Mobile(t));
    match req["action"].as_str().unwrap_or_default() {
        "kick" => {
            let t = target(w, req, level)?;
            joined(run_direct(w, from, "Kick", on(t), vec![]))
        }
        "squelch" | "unsquelch" => {
            let t = target(w, req, level)?;
            let name = if req["action"] == "squelch" {
                "Squelch"
            } else {
                "Unsquelch"
            };
            joined(run_direct(w, from, name, on(t), vec![]))
        }
        "ban" => {
            let t = target(w, req, level)?;
            let account = w.mobile(t).and_then(|m| m.account);
            let done = joined(run_direct(w, from, "Ban", on(t), vec![]))?;
            // In game the BanDurationGump asks afterwards; the panel sends the duration with the ban.
            let duration = req["hours"]
                .as_f64()
                .filter(|h| *h > 0.0)
                .map_or(TimeSpan::MAX, TimeSpan::from_hours_f64);
            let from_text = muo_server::mobile::part1::combat::to_string(w, from);
            let now = w.now;
            if let Some(a) = account.and_then(|a| accounting::account_mut(w, a)) {
                a.set_ban_tags(Some(&from_text), now, duration);
            }
            Ok(done)
        }
        "jail" => {
            require(w, level, "Jail")?;
            let t = target(w, req, level)?;
            let reason = req["reason"].as_str().unwrap_or_default().trim().to_owned();
            if w.mobile(t)
                .is_some_and(|m| m.access_level > AccessLevel::Player)
            {
                return Err("You cannot jail staff members.".into());
            }
            if muo_content::jail::is_player_jailed(w, t) {
                return Err("That player is already jailed.".into());
            }
            muo_content::jail::jail_player(w, from, t, &reason);
            Ok("The player is being jailed.".into())
        }
        "message" => {
            let t = target(w, req, level)?;
            let text = text_arg(req, "text")?;
            muo_server::mobile::part2::messages::send_message(w, t, &text);
            Ok("Message sent.".into())
        }
        "broadcast" => {
            require(w, level, "BCast")?;
            let text = text_arg(req, "text")?;
            CommandSystem::handle(w, from, &format!("BCast {text}"), MessageType::COMMAND);
            Ok("Broadcast sent.".into())
        }
        "save" => {
            require(w, level, "Save")?;
            CommandSystem::handle(w, from, "Save", MessageType::COMMAND);
            Ok("The world has been saved.".into())
        }
        _ => Err("Unknown action.".into()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use muo_server::net_state::{NetStateData, NetStateId};
    use muo_server::type_registry::{Phase, invoke_phase};

    pub(crate) fn world() -> World {
        let mut w = World::new();
        muo_server::server_setup::register(&mut w.types);
        crate::register_content(&mut w.types);
        w.core.base_directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        invoke_phase(&mut w, Phase::Configure);
        // Data is loaded; logs (command log, admin audit) go to a temp folder, not the repo.
        w.core.base_directory = std::env::temp_dir().join("muo-admin-tests");
        invoke_phase(&mut w, Phase::Initialize);
        w
    }

    /// A character on its own account, at `level`; online when `ns` is given.
    pub(crate) fn character(
        w: &mut World,
        user: &str,
        level: AccessLevel,
        ns: Option<u32>,
    ) -> Staff {
        let account = accounting::create_account(w, user, "secret");
        let m = w.new_mobile(&muo_content::player_mobile::PLAYER_MOBILE);
        let mm = w.mobile_mut(m).unwrap();
        (mm.player, mm.access_level, mm.account, mm.name) =
            (true, level, Some(account), Some(user.into()));
        accounting::set_mobile_at(w, account, 0, Some(m));
        if let Some(ns) = ns {
            let data = NetStateData {
                mobile: Some(m),
                ..Default::default()
            };
            w.net_states.insert(NetStateId(ns), data);
            w.mobile_mut(m).unwrap().net_state = Some(NetStateId(ns));
        }
        Staff {
            account,
            character: m,
        }
    }

    #[test]
    fn panel_allows_no_more_than_the_game() {
        let mut w = world();
        let gm = character(&mut w, "gm", AccessLevel::GameMaster, None);
        let cns = character(&mut w, "cns", AccessLevel::Counselor, None);
        let player = character(&mut w, "player", AccessLevel::Player, Some(1));
        let admin = character(&mut w, "admin", AccessLevel::Administrator, Some(2));
        w.mobile_mut(admin.character).unwrap().hidden = true;

        // A player account has no character to act as, so it can't sign in.
        assert!(login_info(&mut w, "player").unwrap().characters.is_empty());
        assert_eq!(login_info(&mut w, "gm").unwrap().characters.len(), 1);

        // Counselors see neither account names nor hidden staff above them.
        let seen = players(&w, AccessLevel::Counselor);
        assert_eq!(seen.as_array().unwrap().len(), 1);
        assert_eq!(seen[0]["account"], Value::Null);
        assert_eq!(players(&w, AccessLevel::GameMaster)[0]["account"], "player");

        let kick = json!({ "action": "kick", "serial": player.character.0.value() });
        assert!(act(&mut w, cns, AccessLevel::Counselor, &kick).is_err());
        // Save is Administrator in game.
        let save = json!({ "action": "save" });
        assert!(act(&mut w, gm, AccessLevel::GameMaster, &save).is_err());
        assert_eq!(
            act(&mut w, gm, AccessLevel::GameMaster, &kick),
            Ok("They have been kicked.".to_owned())
        );

        // A demoted character ends its session.
        assert_eq!(staff_level(&mut w, gm), Some(AccessLevel::GameMaster));
        w.mobile_mut(gm.character).unwrap().access_level = AccessLevel::Player;
        assert_eq!(staff_level(&mut w, gm), None);
    }
}
