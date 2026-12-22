mod alloc;
mod api;
mod chain;
mod config;
mod crypto;
mod db;
mod import;
mod log;
mod payout;
mod service;
mod sync;
mod upgrade;
mod tx;

use anyhow::{anyhow, bail, Context, Result};
use api::{Api, NodeInfo};
use clap::{Parser, Subcommand};
use config::{fmt_ark, fmt_pct, Config, BPS};
use rusqlite::{params, Connection};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sync::{Engine, Me};

const AFTER_HELP: &str = "\
Getting started:
  ark-tbw init                       read your voters as of now (or --from-height N)
  ark-tbw check                      check config, node and secret; changes nothing
  sudo ark-tbw service install       install the systemd service (or: service install --rootless)
  ark-tbw start                      start it;  ark-tbw logs -f  to follow it

Day to day:
  ark-tbw status [--json]            sync height, share, next payout, unpaid totals
  ark-tbw voters [--all]             weight, unpaid and paid per voter
  ark-tbw blocks [-n 50]             your last blocks and how each was split
  ark-tbw payouts [ID]               payout history, or one payout in detail
  ark-tbw share set 60 [--from-height 37900000]
                                     change the voter share (the keep is 100 - share)
  ark-tbw pay-now                    pay out now
  ark-tbw cancel-payout ID           cancel a stuck payout (nothing can be paid twice)
  ark-tbw reload                     re-read the config after editing it
  ark-tbw upgrade [--check]          install the newest release (keeps config, secret, data)

The config is ~/.ark-tbw/config.toml unless -c/--config or ARK_TBW_CONFIG says otherwise.
Every option is explained in config.example.toml. More: ark-tbw <command> --help";

#[derive(Parser)]
#[command(name = "ark-tbw", version, after_help = AFTER_HELP, about = "True block weight reward sharing for ARK Core v3 validators")]
struct Cli {
    /// Config file [default: ~/.ark-tbw/config.toml]
    #[arg(short, long, global = true, env = "ARK_TBW_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the database and read the voters as of the start height
    Init {
        /// Start right after this block (default: validator.start_height, else the confirmed tip)
        #[arg(long)]
        from_height: Option<u64>,
        /// Carry over unpaid balances and the last processed block from a core3-tbw tbw.db
        #[arg(long)]
        import_core3: Option<PathBuf>,
    },
    /// Run the service in the foreground (systemd runs this)
    Run,
    /// Check the config, the node and the secret without changing anything
    Check,
    /// Sync, payout and service state
    Status {
        /// Print it as JSON, for monitoring tools (amounts in base units, times in unix ms)
        #[arg(long)]
        json: bool,
    },
    /// Voters with their weight, unpaid and paid rewards
    Voters {
        /// Include wallets that no longer vote
        #[arg(long)]
        all: bool,
    },
    /// Recent payouts, or one payout in detail
    Payouts {
        /// Show this payout in detail: its transactions and every payment
        id: Option<i64>,
        /// How many payouts to list
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
    },
    /// The validator's processed blocks and how each was split
    Blocks {
        /// How many blocks to list
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Voter share: show the schedule, or change it
    Share {
        #[command(subcommand)]
        action: Option<ShareCmd>,
    },
    /// Ask the running service to pay out now
    PayNow,
    /// Cancel a stuck payout (consumes its nonces; nothing can be paid twice)
    CancelPayout {
        /// Payout id, from  ark-tbw payouts
        id: i64,
    },
    /// Show the service log (journald)
    Logs {
        /// Follow new lines
        #[arg(short, long)]
        follow: bool,
        /// How many lines to show
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: u32,
        /// e.g. "1 hour ago", "today", "2026-11-26 10:00"
        #[arg(long)]
        since: Option<String>,
    },
    /// Install / remove the systemd service (sudo; or --rootless for a user service)
    Service {
        #[command(subcommand)]
        action: service::ServiceCmd,
    },
    /// systemctl start ark-tbw
    Start,
    /// systemctl stop ark-tbw (finishes the current step first)
    Stop,
    /// systemctl restart ark-tbw
    Restart,
    /// Re-read the config without a restart (systemctl reload ark-tbw)
    Reload,
    /// Install the newest release of this network's branch and restart the service.
    /// Config, secret and database are kept. Runs the branch's install.sh.
    Upgrade {
        /// Only show the installed and the latest version
        #[arg(long)]
        check: bool,
        /// Install this release instead of the latest (e.g. 0.2.0 or the full tag)
        #[arg(long)]
        version: Option<String>,
        /// Build from source with Rust instead of downloading the release binary
        #[arg(long)]
        from_source: bool,
        /// Reinstall even when the installed version is the latest
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum ShareCmd {
    /// Change the voter share from a block on (default: the next block to be processed)
    Set {
        /// New voter share in percent, e.g. 60 or 85.5
        percent: String,
        /// First block processed with the new share (default: the next one)
        #[arg(long)]
        from_height: Option<u64>,
    },
}

fn main() {
    // behave like a normal CLI when piped into head / less
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let cli = Cli::parse();
    if let Err(e) = real_main(cli) {
        error!("{e:#}");
        let code = if e.downcast_ref::<Fatal>().is_some() { 2 } else { 1 };
        std::process::exit(code);
    }
}

/// An error that a restart cannot fix (bad config, deep reorg). systemd does not restart on it.
#[derive(Debug)]
struct Fatal(String);
impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Fatal {}

fn config_path(cli: &Cli) -> PathBuf {
    cli.config.clone().unwrap_or_else(config::default_config_path)
}

fn load_config(cli: &Cli) -> Result<Config> {
    Config::load(&config_path(cli)).map_err(|e| anyhow!(Fatal(format!("{e:#}"))))
}

fn real_main(cli: Cli) -> Result<()> {
    match &cli.cmd {
        Cmd::Logs { follow, lines, since } => return service::logs(*follow, *lines, since.as_deref()),
        Cmd::Service { action } => return service::run(action, &config_path(&cli)),
        Cmd::Start => return service::systemctl("start"),
        Cmd::Stop => return service::systemctl("stop"),
        Cmd::Restart => return service::systemctl("restart"),
        Cmd::Reload => return service::systemctl("reload"),
        Cmd::Upgrade { check, version, from_source, force } => {
            return upgrade::run(&config_path(&cli), *check, version.as_deref(), *from_source, *force)
        }
        _ => {}
    }
    let cfg = load_config(&cli)?;
    match &cli.cmd {
        Cmd::Init { from_height, import_core3 } => cmd_init(&cfg, *from_height, import_core3.as_deref()),
        Cmd::Run => cmd_run(&cli, cfg),
        Cmd::Check => cmd_check(&cfg),
        Cmd::Status { json: false } => cmd_status(&cfg),
        Cmd::Status { json: true } => cmd_status_json(&cfg),
        Cmd::Voters { all } => cmd_voters(&cfg, *all),
        Cmd::Payouts { id, limit } => cmd_payouts(&cfg, *id, *limit),
        Cmd::Blocks { limit } => cmd_blocks(&cfg, *limit),
        Cmd::Share { action } => cmd_share(&cfg, action.as_ref()),
        Cmd::PayNow => queue(&cfg, "pay-now", None),
        Cmd::CancelPayout { id } => queue(&cfg, "cancel-payout", Some(id.to_string())),
        _ => unreachable!(),
    }
}

fn open_db(cfg: &Config) -> Result<Connection> {
    let p = cfg.db_path();
    if !p.exists() {
        bail!("no database at {}: run  ark-tbw init", p.display());
    }
    db::open(&p)
}

fn signer_for(cfg: &Config, me: &Me, api: &mut Api) -> Result<tx::Signer> {
    let secret = config::load_secret(cfg)?;
    let keys = crypto::KeyPair::from_passphrase(secret.passphrase.trim()).map_err(|e| anyhow!(e))?;
    if keys.public_hex() != me.public_key {
        bail!(Fatal("the passphrase in the secret file does not belong to the validator wallet".into()));
    }
    let w = api.wallet(&me.address)?.ok_or_else(|| anyhow!("validator wallet not found"))?;
    let second = match (&w.second_public_key, &secret.second_passphrase) {
        (Some(spk), Some(p)) => {
            let k = crypto::KeyPair::from_passphrase(p.trim()).map_err(|e| anyhow!(e))?;
            if &k.public_hex() != spk {
                bail!(Fatal("second_passphrase in the secret file is not the wallet's second passphrase".into()));
            }
            Some(k)
        }
        (Some(_), None) => bail!(Fatal("the validator wallet has a second passphrase: add second_passphrase to the secret file".into())),
        (None, Some(_)) => bail!(Fatal("the secret file has a second_passphrase but the wallet has none".into())),
        (None, None) => None,
    };
    if crypto::looks_like_secret(&cfg.memo, &[&keys.public]) || cfg.keep.iter().any(|k| crypto::looks_like_secret(&k.memo, &[&keys.public])) {
        bail!(Fatal("a payout memo looks like a passphrase; memos are public".into()));
    }
    Ok(tx::Signer { keys, second, network: me.network })
}

fn cmd_init(cfg: &Config, from: Option<u64>, core3: Option<&std::path::Path>) -> Result<()> {
    let _lock = db::lock(&cfg.data_dir)?;
    let mut conn = db::open(&cfg.db_path())?;
    let mut api = Api::new(&cfg.api, cfg.requests_per_minute);
    let imported = match core3 {
        Some(p) => Some(import::read_core3(p)?),
        None => None,
    };
    let start = match (&imported, from) {
        (Some(i), Some(f)) if f != i.last_height => bail!("--from-height {f} differs from the last block core3-tbw processed ({})", i.last_height),
        (Some(i), _) => Some(i.last_height),
        (None, f) => f,
    };
    let h0 = sync::initialize(cfg, &mut api, &mut conn, start)?;
    if let Some(i) = imported {
        let mut c = cfg.clone();
        c.bind_validator(&Me::load(&conn)?.address);
        import::apply(&conn, &c, &i)?;
    }
    info!("initialized at height {h0} with {} API requests. Next: ark-tbw check, then start the service", api.requests);
    Ok(())
}

/// The voter share in force at `height`: the latest change up to it, else the config's.
fn share_at(sched: &[(u64, u64)], height: u64, config_bps: u64) -> u64 {
    sched.iter().rev().find(|(h, _)| *h <= height).map_or(config_bps, |x| x.1)
}

fn cmd_check(cfg: &Config) -> Result<()> {
    let mut api = Api::new(&cfg.api, cfg.requests_per_minute);
    let node = api.node_info()?;
    cfg.check_network(node.pub_key_hash)?;
    let (tip, _) = api.tip()?;
    println!("config      {} OK", cfg.path.display());
    println!("node        {} at height {tip} (network {})", cfg.api, node.pub_key_hash);
    let d = api.validator(&cfg.validator)?.ok_or_else(|| anyhow!("validator {} not found", cfg.validator))?;
    println!("validator   {} {}", d.username.as_deref().unwrap_or("?"), d.address);
    // the share in force: changes made with  ark-tbw share set  override share.percent
    let (sched, next) = if cfg.db_path().exists() {
        let c = db::open(&cfg.db_path())?;
        (db::share_changes(&c)?, db::get_u64(&c, "last_height")?.unwrap_or(0) + 1)
    } else {
        (Vec::new(), 0)
    };
    let split = cfg.with_voter_bps(share_at(&sched, next, cfg.voter_bps))?;
    println!(
        "split       share {} to voters, keep {} to {}",
        fmt_pct(split.voter_bps),
        fmt_pct(split.keep[0].bps),
        if split.keep[0].address.is_empty() { "the validator wallet" } else { split.keep[0].address.as_str() }
    );
    for (h, bps) in sched.iter().filter(|(h, _)| *h > next) {
        println!("            from height {h}: share {}, keep {}", fmt_pct(*bps), fmt_pct(BPS - bps));
    }
    if cfg.sweeps(&d.address) {
        let mut now = String::new();
        if cfg.db_path().exists() {
            let c = db::open(&cfg.db_path())?;
            if db::get_u64(&c, "last_height")?.is_some() {
                let me = Me { username: String::new(), address: d.address.clone(), public_key: d.public_key.clone().unwrap_or_default(), network: node.pub_key_hash };
                let extra = payout::sweepable(cfg, &me, &mut api, &c, d.balance)?;
                now = format!(", {} {} extra right now", fmt_ark(extra as i128), "ARK");
            }
        }
        println!("sweep       on{now}");
    }
    for b in &cfg.broadcast {
        let mut a = Api::new(b, 0);
        match a.tip() {
            Ok((h, _)) => println!("broadcast   {b} at height {h}"),
            Err(e) => println!("broadcast   {b} UNREACHABLE: {e:#}"),
        }
    }
    if cfg.payout_enabled {
        let me = Me {
            username: d.username.clone().unwrap_or_default(),
            address: d.address.clone(),
            public_key: d.public_key.clone().unwrap_or_default(),
            network: node.pub_key_hash,
        };
        let s = signer_for(cfg, &me, &mut api)?;
        println!("secret      OK (signs as {}{})", s.address(), if s.second.is_some() { ", with second passphrase" } else { "" });
        println!("balance     {} ARK", fmt_ark(d.balance as i128));
    } else {
        println!("payouts     SHADOW mode: payouts are computed and recorded, nothing is sent");
    }
    if cfg.db_path().exists() {
        let c = db::open(&cfg.db_path())?;
        if let Some(h) = db::get_u64(&c, "last_height")? {
            println!("database    {} processed to {h} ({} behind)", cfg.db_path().display(), tip.saturating_sub(h));
        }
    } else {
        println!("database    not created yet: run  ark-tbw init");
    }
    Ok(())
}

fn queue(cfg: &Config, cmd: &str, arg: Option<String>) -> Result<()> {
    let conn = open_db(cfg)?;
    conn.execute("INSERT INTO commands(cmd,arg,created_at) VALUES(?1,?2,?3)", params![cmd, arg, db::now()])?;
    if db::is_locked(&cfg.data_dir) {
        println!("queued; the running service picks it up within {} s (watch: ark-tbw logs -f)", cfg.poll_seconds);
    } else {
        println!("queued, but the service is not running: it runs when the service starts");
    }
    Ok(())
}

fn cmd_share(cfg: &Config, action: Option<&ShareCmd>) -> Result<()> {
    let conn = open_db(cfg)?;
    let last = db::get_u64(&conn, "last_height")?.unwrap_or(0);
    match action {
        None => {
            let start = db::get_u64(&conn, "start_height")?.unwrap_or(0);
            println!("from height {start:>10}  share {:>7}  keep {:>7}  (config)", fmt_pct(cfg.voter_bps), fmt_pct(BPS - cfg.voter_bps));
            for (h, bps) in db::share_changes(&conn)? {
                println!("from height {h:>10}  share {:>7}  keep {:>7}", fmt_pct(bps), fmt_pct(BPS - bps));
            }
            println!("processed up to {last}");
        }
        Some(ShareCmd::Set { percent, from_height }) => {
            let bps = config::parse_percent(&toml::Value::String(percent.clone()))?;
            cfg.with_voter_bps(bps)?;
            let h = from_height.unwrap_or(last + 1);
            if h <= last {
                bail!("blocks up to {last} are already processed; choose a height above {last}");
            }
            conn.execute("INSERT OR REPLACE INTO share_changes(height,voter_bps,created_at) VALUES(?1,?2,?3)", params![h as i64, bps as i64, db::now()])?;
            println!("share {} / keep {} from block {h} on. The running service applies it without a restart.", fmt_pct(bps), fmt_pct(BPS - bps));
            println!("(share.percent in the config, {}, is only the starting value.)", fmt_pct(cfg.voter_bps));
        }
    }
    Ok(())
}

fn cmd_status(cfg: &Config) -> Result<()> {
    let conn = open_db(cfg)?;
    let me = Me::load(&conn)?;
    let last = db::get_u64(&conn, "last_height")?.unwrap_or(0);
    let start = db::get_u64(&conn, "start_height")?.unwrap_or(0);
    let lp = db::get_u64(&conn, "last_payout_height")?.unwrap_or(0);
    let own: i64 = conn.query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get(0))?;
    let own_since: i64 = conn.query_row("SELECT COUNT(*) FROM blocks WHERE height > ?1", params![lp as i64], |r| r.get(0))?;
    let mut api = Api::new(&cfg.api, cfg.requests_per_minute);
    let tip = api.tip().map(|t| t.0).ok();
    println!("validator    {} {}", me.username, me.address);
    println!("service      {}", if db::is_locked(&cfg.data_dir) { "running" } else { "not running" });
    println!("mode         {}", if cfg.payout_enabled { "live payouts" } else { "SHADOW (nothing is sent)" });
    match tip {
        Some(t) => println!("processed    {last} (tip {t}, {} behind; {} kept back for confirmations)", t.saturating_sub(last), cfg.confirmations),
        None => println!("processed    {last} (node unreachable)"),
    }
    println!("since        height {start}: {own} forged blocks processed");
    let sched = db::share_changes(&conn)?;
    let bps = share_at(&sched, last + 1, cfg.voter_bps);
    println!("share / keep {} / {}", fmt_pct(bps), fmt_pct(BPS - bps));
    if cfg.every_blocks > 0 {
        println!("next payout  after {} more forged blocks ({own_since}/{})", (cfg.every_blocks as i64 - own_since).max(0), cfg.every_blocks);
    }
    if !cfg.at.is_empty() {
        println!("payout times {} UTC", cfg.at.iter().map(|(h, m)| format!("{h:02}:{m:02}")).collect::<Vec<_>>().join(", "));
    }
    let (vu, ku): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(CASE WHEN kind='voter' THEN unpaid END),0), COALESCE(SUM(CASE WHEN kind='keep' THEN unpaid END),0) FROM accounts",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let own_unpaid = own_since_payout(&conn, lp)?;
    let (vu, ku) = (vu + own_unpaid, ku - own_unpaid);
    let own_note = if own_unpaid > 0 { format!(" ({} ARK to your own voting wallets)", fmt_ark(own_unpaid as i128)) } else { String::new() };
    println!("unpaid       {} ARK to voters{own_note} · keep {} ARK", fmt_ark(vu as i128), fmt_ark(ku as i128));
    let voting: i64 = conn.query_row("SELECT COUNT(*) FROM wallets WHERE voting=1", [], |r| r.get(0))?;
    println!("voters       {voting}");
    if let Some(id) = payout::pending_payout(&conn)? {
        println!("IN PROGRESS  payout #{id}: see  ark-tbw payouts {id}");
    }
    if let Some(v) = db::get(&conn, "last_check")? {
        let mut it = v.split(' ');
        let t = it.next().and_then(|t| t.parse::<i64>().ok()).and_then(|t| chrono::DateTime::from_timestamp(t, 0));
        let n: u64 = it.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let when = t.map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_default();
        if n == 0 {
            println!("voter check  {when}: all match the node (hourly)");
        } else {
            println!("voter check  {when}: repaired {n} wallet(s), see  ark-tbw logs");
        }
    }
    let lt = db::get_u64(&conn, "last_payout_time")?.unwrap_or(0);
    println!("last payout  height {lp}, {}", chrono::DateTime::from_timestamp(lt as i64, 0).map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_default());
    Ok(())
}

/// Ledger units as a base-unit string: arktoshi (1e-8 ARK), as on chain.
fn base_units(units: i64) -> String {
    units.to_string()
}

/// ARK Core epoch (2017-03-21 13:00:00 UTC): block timestamps count seconds from it.
const CORE_EPOCH: i64 = 1_490_101_200;

/// A block timestamp as unix milliseconds.
fn core_ms(ts: i64) -> i64 {
    (ts + CORE_EPOCH) * 1000
}

/// `status --json`: the facts of `status` plus the last blocks, payout periods and payouts, for
/// monitoring. Amounts are base-unit strings (arktoshi, 8 decimals), times unix milliseconds.
/// Fields are only ever added. Reads the database only: no network calls.
fn cmd_status_json(cfg: &Config) -> Result<()> {
    let conn = open_db(cfg)?;
    let out = status_json(cfg, &conn, db::is_locked(&cfg.data_dir))?;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

/// The voters' share earned by the operator's own voting wallets since the last payout: it is
/// credited to the keep account, so it is moved from the keep to the voters when reporting.
fn own_since_payout(conn: &Connection, last_payout: u64) -> Result<i64> {
    Ok(conn.query_row("SELECT COALESCE(SUM(to_own),0) FROM blocks WHERE height > ?1", params![last_payout as i64], |r| r.get(0))?)
}

fn status_json(cfg: &Config, conn: &Connection, running: bool) -> Result<serde_json::Value> {
    use serde_json::{json, Value};
    let me = Me::load(conn)?;
    let meta = |k: &str| db::get_u64(conn, k);
    let last = meta("last_height")?.unwrap_or(0);
    let start = meta("start_height")?.unwrap_or(0);
    let lp = meta("last_payout_height")?.unwrap_or(0);
    let lpt = meta("last_payout_time")?.unwrap_or(0) as i64;
    let count = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
    let sum = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };

    let sched = db::share_changes(conn)?;
    let bps = share_at(&sched, last + 1, cfg.voter_bps);
    let pending_terms: Vec<Value> = sched.iter().filter(|(h, _)| *h > last + 1).map(|(h, b)| json!({ "share_bp": b, "from_height": h })).collect();
    let keep_address = cfg.keep.first().map(|k| k.address.clone()).filter(|a| !a.is_empty() && !a.eq_ignore_ascii_case(&me.address));
    let at: Vec<String> = cfg.at.iter().map(|(h, m)| format!("{h:02}:{m:02}")).collect();
    // stored by the running service; not valid while a payout is in flight
    let sweep_now = match db::get(conn, "sweep_now")? {
        Some(v) if cfg.sweeps(&me.address) && payout::pending_payout(conn)?.is_none() => v.split_once(' ').and_then(|(t, u)| Some((t.parse::<i64>().ok()?, u.parse::<i64>().ok()?))),
        _ => None,
    };
    let terms = json!({
        "share_bp": bps,
        "keep_bp": BPS - bps,
        "keep_address": keep_address,
        "share_fees": cfg.share_fees,
        "every_blocks": (cfg.every_blocks > 0).then_some(cfg.every_blocks),
        "at": at,
        "min_amount": base_units(cfg.min_amount as i64),
        "sweep": cfg.sweeps(&me.address),
        "sweep_now": sweep_now.map(|x| base_units(x.1)),
        "sweep_now_at": sweep_now.map(|x| x.0 * 1000),
    });

    let own_since: i64 = conn.query_row("SELECT COUNT(*) FROM blocks WHERE height > ?1", params![lp as i64], |r| r.get(0))?;
    let next_payout = json!({
        "own_blocks": own_since,
        "blocks_left": (cfg.every_blocks > 0).then(|| (cfg.every_blocks as i64 - own_since).max(0)),
        "at": next_time(cfg, lpt).map(|t| t * 1000),
    });
    let last_check = db::get(conn, "last_check")?.map(|c| {
        let mut it = c.split(' ');
        json!({ "at": it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) * 1000, "changes": it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0) })
    });
    let (vu, ku): (i64, i64) = conn.query_row(
        "SELECT COALESCE(SUM(CASE WHEN kind='voter' THEN unpaid END),0), COALESCE(SUM(CASE WHEN kind='keep' THEN unpaid END),0) FROM accounts",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // The own share earned since the last payout sits in the keep account, but belongs to the voters' share.
    let own_unpaid = own_since_payout(conn, lp)?;
    let (vu, ku) = (vu + own_unpaid, ku - own_unpaid);

    // The validator's forged blocks and how each was split.
    let mut st = conn.prepare("SELECT height, ts, reward, fee, voter_bps, voters, to_voters, to_keep, to_own FROM blocks ORDER BY height DESC LIMIT 5")?;
    let recent: Vec<Value> = st
        .query_map([], |r| {
            Ok(json!({
                "height": r.get::<_, i64>(0)?, "at": core_ms(r.get(1)?), "reward": base_units(r.get(2)?), "fee": base_units(r.get(3)?),
                "share_bp": r.get::<_, i64>(4)?, "voters": r.get::<_, i64>(5)?, "payout": base_units(r.get(6)?), "kept": base_units(r.get(7)?),
                "own": base_units(r.get(8)?),
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let blocks = json!({
        "count": count("SELECT COUNT(*) FROM blocks")?,
        "since_height": start,
        "recent": recent,
    });

    // Payout periods: the blocks after one payout's height up to the next. The open one first.
    // expected = the voters' share of those blocks; own = the part of it earned by the operator's
    // own voting wallets (credited to the keep); paid = what voter accounts were paid plus own.
    let period = |from: u64, to: u64| -> Result<(i64, i64, i64, Option<i64>)> {
        let (n, sum, own, first): (i64, i64, i64, Option<i64>) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(to_voters),0), COALESCE(SUM(to_own),0), MIN(ts) FROM blocks WHERE height > ?1 AND height <= ?2",
            params![from as i64, to as i64],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        Ok((n, sum, own, first.map(core_ms)))
    };
    let mut periods = Vec::new();
    let (n, expected, own, first) = period(lp, last)?;
    periods.push(json!({
        "from_height": lp + 1, "to_height": last, "start": first, "end": Value::Null, "status": "open", "mode": Value::Null, "payout_id": Value::Null,
        "blocks": n, "expected": base_units(expected), "own": base_units(own), "paid": "0", "voters": 0,
    }));
    let mut st = conn.prepare(
        "SELECT p.id, p.created_at, p.height, p.mode, p.status,
                (SELECT MAX(q.height) FROM payouts q WHERE q.id < p.id),
                COALESCE((SELECT SUM(i.amount) FROM payout_items i JOIN accounts a ON a.address=i.account WHERE i.payout_id=p.id AND a.kind='voter' AND i.status IN ('paid','shadow')),0),
                (SELECT COUNT(*) FROM payout_items i JOIN accounts a ON a.address=i.account WHERE i.payout_id=p.id AND a.kind='voter')
         FROM payouts p ORDER BY p.id DESC LIMIT 6",
    )?;
    type Row = (i64, i64, i64, String, String, Option<i64>, i64, i64);
    let rows: Vec<Row> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, at, h, mode, status, prev, paid, voters) in rows {
        let from = prev.map(|p| p as u64).unwrap_or(start).min(h as u64);
        let (n, expected, own, first) = period(from, h as u64)?;
        let paid = paid + if status == "done" { own } else { 0 };
        periods.push(json!({
            "from_height": from + 1, "to_height": h, "start": first, "end": at * 1000, "status": status, "mode": mode, "payout_id": id,
            "blocks": n, "expected": base_units(expected), "own": base_units(own), "paid": base_units(paid), "voters": voters,
        }));
    }

    // Live payouts, all time.
    let paid = json!({
        "count": count("SELECT COUNT(*) FROM payouts WHERE mode='live' AND status='done'")?,
        "total": base_units(sum("SELECT COALESCE(SUM(i.amount),0) FROM payout_items i JOIN payouts p ON p.id=i.payout_id WHERE p.mode='live' AND i.status='paid'")?),
        "fees": base_units(sum("SELECT COALESCE(SUM(fee),0) FROM slots WHERE status='confirmed'")?),
        "failed": count("SELECT COUNT(*) FROM payout_items WHERE status='failed'")?,
        "pending": count("SELECT COUNT(*) FROM payouts WHERE status='pending'")?,
    });
    let mut st = conn.prepare(
        "SELECT p.id, p.created_at, p.height, p.mode, p.status, p.reason,
                (SELECT COUNT(*) FROM payout_items i JOIN accounts a ON a.address=i.account WHERE i.payout_id=p.id AND a.kind='voter'),
                COALESCE((SELECT SUM(i.amount) FROM payout_items i WHERE i.payout_id=p.id),0),
                COALESCE((SELECT SUM(i.amount) FROM payout_items i JOIN accounts a ON a.address=i.account WHERE i.payout_id=p.id AND a.kind='voter'),0),
                COALESCE((SELECT SUM(s.fee) FROM slots s WHERE s.payout_id=p.id),0),
                COALESCE((SELECT SUM(b.to_own) FROM blocks b WHERE b.height <= p.height
                          AND b.height > COALESCE((SELECT MAX(q.height) FROM payouts q WHERE q.id < p.id), -1)),0),
                p.sweep
         FROM payouts p ORDER BY p.id DESC LIMIT 5",
    )?;
    let payouts: Vec<Value> = st
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "at": r.get::<_, i64>(1)? * 1000, "height": r.get::<_, i64>(2)?, "mode": r.get::<_, String>(3)?,
                "status": r.get::<_, String>(4)?, "reason": r.get::<_, String>(5)?, "voters": r.get::<_, i64>(6)?,
                "total": base_units(r.get(7)?), "to_voters": base_units(r.get::<_, i64>(8)? + r.get::<_, i64>(10)?), "own": base_units(r.get(10)?),
                "fees": base_units(r.get(9)?), "sweep": base_units(r.get(11)?),
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let network = match me.network {
        23 => Some("mainnet"),
        30 => Some("devnet"),
        _ => None,
    };
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "validator": { "name": me.username, "address": me.address, "network": network, "pub_key_hash": me.network, "nethash": db::get(conn, "nethash")? },
        "chain": "core",
        "symbol": if me.network == 30 { "DARK" } else { "ARK" },
        "decimals": 8,
        "live": cfg.payout_enabled,
        "running": running,
        "indexed": { "height": last, "at": meta("last_ts")?.map(|t| core_ms(t as i64)) },
        "terms": terms,
        "pending_terms": pending_terms,
        "next_payout": next_payout,
        "last_payout": { "height": lp, "at": lpt * 1000 },
        "last_check": last_check,
        "settling": count("SELECT COUNT(*) FROM payouts WHERE status='pending'")?,
        "in_flight": count("SELECT COUNT(*) FROM slots WHERE status='pending'")?,
        "voters": count("SELECT COUNT(*) FROM wallets WHERE voting=1")?,
        "unpaid": { "voters": base_units(vu), "keep": base_units(ku) },
        "blocks": blocks,
        "periods": periods,
        "paid": paid,
        "payouts": payouts,
    }))
}

/// The first payout.at time after the last payout (unix seconds); due once it has passed.
fn next_time(cfg: &Config, last_payout: i64) -> Option<i64> {
    let day = chrono::DateTime::from_timestamp(last_payout, 0)?.date_naive();
    (0..3u64)
        .flat_map(|d| cfg.at.iter().map(move |(h, m)| (day + chrono::Days::new(d)).and_hms_opt(*h, *m, 0).unwrap().and_utc().timestamp()))
        .filter(|t| *t > last_payout)
        .min()
}

fn cmd_voters(cfg: &Config, all: bool) -> Result<()> {
    let conn = open_db(cfg)?;
    let mut st = conn.prepare(
        "SELECT w.address, w.balance + w.locked, w.voting, COALESCE(a.unpaid,0), COALESCE(a.paid,0)
         FROM wallets w LEFT JOIN accounts a ON a.address = w.address
         WHERE ?1 OR w.voting = 1 ORDER BY w.balance + w.locked DESC",
    )?;
    let rows = st.query_map(params![all], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)))?;
    println!("{:<36} {:>18} {:>14} {:>14}  note", "address", "weight ARK", "unpaid ARK", "paid ARK");
    for r in rows {
        let (a, w, v, u, p) = r?;
        let mut note = Vec::new();
        if v == 0 {
            note.push("not voting".to_string());
        }
        if cfg.blacklist.contains(&a) {
            note.push("blacklisted".into());
        }
        if !cfg.whitelist.is_empty() && !cfg.whitelist.contains(&a) {
            note.push("not whitelisted".into());
        }
        if (w as u64) < cfg.min_vote {
            note.push("below minimum".into());
        }
        if cfg.max_vote > 0 && w as u64 > cfg.max_vote {
            note.push("capped".into());
        }
        if let Some(c) = cfg.custom.get(&a) {
            note.push(format!("rate {}", fmt_pct(*c)));
        }
        if let Some(t) = cfg.redirect.get(&a) {
            note.push(format!("paid to {t}"));
        }
        println!("{:<36} {:>18} {:>14} {:>14}  {}", a, fmt_ark(w as i128), fmt_ark(u as i128), fmt_ark(p as i128), note.join(", "));
    }
    Ok(())
}

fn cmd_blocks(cfg: &Config, limit: usize) -> Result<()> {
    let conn = open_db(cfg)?;
    let mut st = conn.prepare("SELECT height, ts, reward + fee, voter_bps, voters, to_voters, to_keep, to_own FROM blocks ORDER BY height DESC LIMIT ?1")?;
    let rows = st.query_map(params![limit as i64], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?, r.get::<_, i64>(7)?))
    })?;
    // "shared" is the voters' share, including what your own voting wallets earned ("own of it")
    println!("{:>10}  {:<20} {:>12} {:>7} {:>6} {:>14} {:>14} {:>14}", "height", "time (UTC)", "reward", "share", "voters", "shared", "own of it", "kept");
    for r in rows {
        let (h, ts, total, bps, n, v, res, own) = r?;
        let t = chrono::DateTime::from_timestamp(ts + CORE_EPOCH, 0).map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default();
        println!(
            "{h:>10}  {t:<20} {:>12} {:>7} {n:>6} {:>14} {:>14} {:>14}",
            fmt_ark(total as i128),
            fmt_pct(bps as u64),
            fmt_ark(v as i128),
            fmt_ark(own as i128),
            fmt_ark(res as i128)
        );
    }
    Ok(())
}

fn cmd_payouts(cfg: &Config, id: Option<i64>, limit: usize) -> Result<()> {
    let conn = open_db(cfg)?;
    match id {
        None => {
            let mut st = conn.prepare(
                "SELECT p.id, p.created_at, p.height, p.mode, p.status, p.reason, COUNT(i.account), COALESCE(SUM(i.amount),0)
                 FROM payouts p LEFT JOIN payout_items i ON i.payout_id = p.id GROUP BY p.id ORDER BY p.id DESC LIMIT ?1",
            )?;
            let rows = st.query_map(params![limit as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, i64>(6)?, r.get::<_, i64>(7)?))
            })?;
            println!("{:>5}  {:<17} {:>10} {:<7} {:<8} {:>6} {:>14}  reason", "id", "created (UTC)", "height", "mode", "status", "items", "ARK");
            for r in rows {
                let (id, at, h, mode, status, reason, n, sum) = r?;
                let t = chrono::DateTime::from_timestamp(at, 0).map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
                println!("{id:>5}  {t:<17} {h:>10} {mode:<7} {status:<8} {n:>6} {:>14}  {reason}", fmt_ark(sum as i128));
            }
        }
        Some(id) => {
            let mut st = conn.prepare("SELECT nonce, fee, status, COALESCE(tx_id,''), attempts, COALESCE(last_error,'') FROM slots WHERE payout_id=?1 ORDER BY nonce")?;
            let rows = st.query_map(params![id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, String>(5)?)))?;
            println!("transactions of payout #{id}:");
            for r in rows {
                let (n, fee, status, txid, att, err) = r?;
                println!("  nonce {n}  fee {}  {status}  {txid}  broadcasts {att}  {err}", fmt_ark(fee as i128));
            }
            let mut st = conn.prepare("SELECT account, recipient, amount, COALESCE(slot,-1), status FROM payout_items WHERE payout_id=?1 ORDER BY amount DESC")?;
            let rows = st.query_map(params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?)))?;
            println!("payments:");
            for r in rows {
                let (a, to, amt, slot, status) = r?;
                let to = if to == a { String::new() } else { format!(" -> {to}") };
                let slot = if slot < 0 { "no tx".into() } else { format!("nonce {slot}") };
                println!("  {a}{to}  {} ARK  {slot}  {status}", fmt_ark(amt as i128));
            }
        }
    }
    Ok(())
}

/// When the next time-based payout is due, given the last one.
fn time_due(cfg: &Config, last_payout: i64, now: i64) -> bool {
    if cfg.at.is_empty() {
        return false;
    }
    let Some(last) = chrono::DateTime::from_timestamp(last_payout, 0) else { return false };
    let day = last.date_naive();
    for d in 0..3 {
        let date = day + chrono::Days::new(d);
        for (h, m) in &cfg.at {
            let t = date.and_hms_opt(*h, *m, 0).unwrap().and_utc().timestamp();
            if t > last_payout && t <= now {
                return true;
            }
        }
    }
    false
}

fn cmd_run(cli: &Cli, mut cfg: Config) -> Result<()> {
    let _lock = db::lock(&cfg.data_dir)?;
    let stop = Arc::new(AtomicBool::new(false));
    let hup = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, stop.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, hup.clone())?;

    let mut conn = open_db(&cfg)?;
    let me = Me::load(&conn)?;
    cfg.bind_validator(&me.address);
    let mut api = Api::new(&cfg.api, cfg.requests_per_minute);
    let mut node = api.node_info()?;
    if node.pub_key_hash != me.network || db::get(&conn, "nethash")?.as_deref() != Some(node.nethash.as_str()) {
        bail!(Fatal(format!("{} is on a different network than this database", cfg.api)));
    }
    cfg.check_network(node.pub_key_hash).map_err(|e| Fatal(format!("{e:#}")))?;
    let mut signer = if cfg.payout_enabled { Some(signer_for(&cfg, &me, &mut api)?) } else { None };
    info!(
        "ark-tbw {} started for {} ({}), {} mode, node {}",
        env!("CARGO_PKG_VERSION"),
        me.username,
        me.address,
        if cfg.payout_enabled { "live payout" } else { "SHADOW" },
        cfg.api
    );
    let mut last_reconcile: Option<Instant> = None;
    // the API lagging behind its own tip: (first missing height, since, warned)
    let mut lag: Option<(u64, Instant, bool)> = None;
    let mut last_node_refresh = Instant::now();
    // the stored sweep amount: what it was worked out for, and when
    let mut sweep_seen: Option<(String, Instant)> = None;

    'main: while !stop.load(Ordering::Relaxed) {
        if hup.swap(false, Ordering::Relaxed) {
            match Config::load(&config_path(cli)).and_then(|mut c| {
                c.bind_validator(&me.address);
                c.check_network(node.pub_key_hash)?;
                if c.api != cfg.api || c.validator != cfg.validator || c.data_dir != cfg.data_dir {
                    bail!("network.api, validator.name and storage.data_dir need a restart");
                }
                Ok(c)
            }) {
                Ok(c) => {
                    let s = if c.payout_enabled { Some(signer_for(&c, &me, &mut api)?) } else { None };
                    cfg = c;
                    signer = s;
                    info!("config reloaded ({} mode); voter share changes go through  ark-tbw share set", if cfg.payout_enabled { "live" } else { "shadow" });
                }
                Err(e) => error!("config NOT reloaded, keeping the old one: {e:#}"),
            }
        }
        if last_node_refresh.elapsed() > Duration::from_secs(3600) {
            if let Ok(n) = api.node_info() {
                node = n;
            }
            last_node_refresh = Instant::now();
        }
        let step = (|| -> Result<()> {
            // commands from the CLI
            let cmds: Vec<(i64, String, Option<String>)> = {
                let mut st = conn.prepare("SELECT id, cmd, arg FROM commands WHERE done_at IS NULL ORDER BY id")?;
                let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            let mut pay_now = false;
            for (id, cmd, arg) in cmds {
                let result = match cmd.as_str() {
                    "pay-now" => {
                        pay_now = true;
                        "ok".to_string()
                    }
                    "cancel-payout" => match &signer {
                        Some(s) => {
                            let pid: i64 = arg.as_deref().unwrap_or("0").parse().unwrap_or(0);
                            match payout::cancel(&cfg, &node, &mut api, &mut conn, &me, s, pid) {
                                Ok(n) => {
                                    info!("payout #{pid}: sent {n} cancelling transaction(s)");
                                    "ok".into()
                                }
                                Err(e) => {
                                    error!("cancel payout #{pid}: {e:#}");
                                    format!("{e:#}")
                                }
                            }
                        }
                        None => "shadow mode has nothing to cancel".into(),
                    },
                    _ => "unknown command".into(),
                };
                conn.execute("UPDATE commands SET done_at=?1, result=?2 WHERE id=?3", params![db::now(), result, id])?;
            }

            // settle transactions in flight
            if cfg.payout_enabled {
                payout::resolve(&cfg, &mut api, &mut conn, &me, signer.as_ref())?;
            }

            // follow the chain
            let (tip, _) = api.tip()?;
            let target = tip.saturating_sub(cfg.confirmations);
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let behind = target.saturating_sub(db::get_u64(&conn, "last_height")?.unwrap_or(0));
                let res = {
                    let mut eng = Engine::load(&cfg, &mut api, &mut conn)?;
                    eng.sync_chunk(target)?
                };
                let Some(r) = res else { break };
                if behind > 200 {
                    info!("caught up to {} ({} forged blocks in this chunk, {} to go)", r.height, r.own_blocks, target.saturating_sub(r.height));
                }
                if r.payout_due {
                    do_payout(&cfg, &node, &me, signer.as_ref(), &mut api, &mut conn, r.height, "block count")?;
                }
            }
            let last = db::get_u64(&conn, "last_height")?.unwrap_or(0);
            let lpt = db::get_u64(&conn, "last_payout_time")?.unwrap_or(0) as i64;
            if pay_now {
                do_payout(&cfg, &node, &me, signer.as_ref(), &mut api, &mut conn, last, "manual")?;
            } else if time_due(&cfg, lpt, db::now()) {
                do_payout(&cfg, &node, &me, signer.as_ref(), &mut api, &mut conn, last, "schedule")?;
            }
            let caught_up = last + cfg.confirmations + 5 >= tip;
            if caught_up && last_reconcile.map_or(true, |t| t.elapsed() > Duration::from_secs(3600)) {
                let mut eng = Engine::load(&cfg, &mut api, &mut conn)?;
                let checked = eng.reconcile()?;
                match checked {
                    // logged once after a start; later hourly checks only when they repair something
                    Some(0) if last_reconcile.is_none() => info!("voter check: all {} voters match the node", eng.wallets.values().filter(|w| w.voting).count()),
                    Some(0) => {}
                    Some(n) => warn!("voter check: repaired {n} wallet(s)"),
                    None => {}
                }
                if let Some(n) = checked {
                    db::set(&conn, "last_check", &format!("{} {n}", db::now()))?;
                }
                last_reconcile = Some(Instant::now());
            }
            // about what a payout would sweep, for  status --json : after payouts, else every 10
            // minutes (forged blocks hardly change it). Only shown, so a failure waits for the next time.
            if caught_up {
                let key: String = conn.query_row("SELECT COALESCE(MAX(id),0) || ' ' || COALESCE(SUM(status='pending'),0) FROM payouts", [], |r| r.get(0))?;
                let key = format!("{key} {}", cfg.sweeps(&me.address));
                if !sweep_seen.as_ref().is_some_and(|(k, t)| *k == key && t.elapsed() < Duration::from_secs(600)) {
                    let _ = payout::store_sweep_now(&cfg, &me, &mut api, &conn);
                    sweep_seen = Some((key, Instant::now()));
                }
            }
            Ok(())
        })();
        match step {
            Ok(()) => {
                if let Some((h, since, true)) = lag.take() {
                    info!("the API serves blocks again (block {h} was missing for {} s)", since.elapsed().as_secs());
                }
            }
            Err(e) if e.downcast_ref::<sync::Lagging>().is_some() => {
                // a node behind the API is a few blocks behind: wait quietly, warn if it lasts
                let h = e.downcast_ref::<sync::Lagging>().map(|l| l.0).unwrap_or(0);
                let (_, since, warned) = lag.get_or_insert((h, Instant::now(), false));
                if !*warned && since.elapsed() > Duration::from_secs(120) {
                    warn!("{e} for {} s: a node behind {} lags; waiting", since.elapsed().as_secs(), cfg.api);
                    *warned = true;
                }
            }
            Err(e) => {
                if e.to_string().contains("reorganised") {
                    return Err(anyhow!(Fatal(format!("{e:#}"))));
                }
                error!("{e:#}");
            }
        }
        for _ in 0..cfg.poll_seconds {
            if stop.load(Ordering::Relaxed) || hup.load(Ordering::Relaxed) {
                continue 'main;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    info!("stopped cleanly");
    Ok(())
}

fn do_payout(cfg: &Config, node: &NodeInfo, me: &Me, signer: Option<&tx::Signer>, api: &mut Api, conn: &mut Connection, height: u64, reason: &str) -> Result<()> {
    match signer {
        Some(s) if cfg.payout_enabled => payout::run_live(cfg, node, me, s, api, conn, height, reason).context("payout"),
        _ => payout::run_shadow(cfg, node, me, conn, height, reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_times() {
        let t = "[network]\napi=\"http://x/api\"\n[validator]\nname=\"d\"\n[share]\npercent=50\n[payout]\nat=[\"00:00\",\"12:00\"]\n";
        let c = Config::parse(t, std::path::Path::new("/tmp/c.toml")).unwrap();
        let base = chrono::NaiveDate::from_ymd_opt(2026, 11, 26).unwrap();
        let ts = |h: u32, m: u32| base.and_hms_opt(h, m, 0).unwrap().and_utc().timestamp();
        assert!(!time_due(&c, ts(0, 0), ts(11, 59)));
        assert!(time_due(&c, ts(0, 0), ts(12, 0)));
        assert!(time_due(&c, ts(12, 0), ts(23, 59) + 61));
        assert!(!time_due(&c, ts(12, 0), ts(23, 59)));
        // down for two days: one payout, not one per missed slot
        assert!(time_due(&c, ts(12, 0) - 2 * 86400, ts(13, 0)));
    }

    #[test]
    fn share_in_force_follows_the_schedule() {
        let sched = [(100, 5000), (200, 6000)];
        assert_eq!(share_at(&[], 150, 7500), 7500);
        assert_eq!(share_at(&sched, 99, 7500), 7500);
        assert_eq!(share_at(&sched, 100, 7500), 5000);
        assert_eq!(share_at(&sched, 250, 7500), 6000);
    }

    #[test]
    fn status_json_shape() {
        // 80% share; the keep address votes too, so a quarter of the voters' share is credited to
        // the keep: it must still read as paid to voters (80/20), with that part shown as own.
        let k = "AKdr5d9AMEnsKYxpDcoHdyyjSCKVx3r9Nj";
        let t = format!("[network]\napi=\"http://x/api\"\n[validator]\nname=\"geops\"\n[share]\npercent=80\ninclude_self=true\nkeep_address=\"{k}\"\n[payout]\nevery_blocks=10\nat=[\"12:00\"]\nenabled=false\n");
        let c = Config::parse(&t, std::path::Path::new("/tmp/c.toml")).unwrap();
        let path = std::env::temp_dir().join(format!("ark-tbw-status-json-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let conn = db::open(&path).unwrap();
        let v = "AU1TGCYoWzBnGMyMK9GTS8BG6EFbgc5xxC";
        for (key, val) in [
            ("username", "geops"), ("validator_address", "AXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX"), ("validator_public_key", "02ab"), ("network", "23"),
            ("nethash", "6e84"), ("start_height", "100"), ("last_height", "300"), ("last_ts", "100"),
            ("last_payout_height", "200"), ("last_payout_time", "1764990000"), ("last_check", "1764999000 2"),
        ] {
            db::set(&conn, key, val).unwrap();
        }
        // each block: 2 ARK, 1.6 to voters (1.2 to v, 0.4 to the voting keep address), 0.4 kept
        conn.execute_batch(&format!(
            "INSERT INTO blocks(height,id,ts,reward,fee,voter_bps,voters,weight,to_voters,to_keep,to_own) VALUES(150,'a',50,200000000,0,8000,2,4,160000000,40000000,40000000);
             INSERT INTO blocks(height,id,ts,reward,fee,voter_bps,voters,weight,to_voters,to_keep,to_own) VALUES(250,'b',90,200000000,0,8000,2,4,160000000,40000000,40000000);
             INSERT INTO accounts VALUES('{v}','voter',120000000,120000000);
             INSERT INTO accounts VALUES('{k}','keep',80000000,80000000);
             INSERT INTO wallets VALUES('{v}',NULL,1000,0,1,0,100);
             INSERT INTO allocations VALUES(150,'{v}',3,120000000);
             INSERT INTO allocations VALUES(150,'{k}',0,40000000);
             INSERT INTO allocations VALUES(250,'{v}',3,120000000);
             INSERT INTO allocations VALUES(250,'{k}',0,40000000);
             INSERT INTO payouts(id,created_at,height,mode,status,reason) VALUES(1,1764990000,200,'live','done','every 10 blocks');
             INSERT INTO payout_items VALUES(1,'{v}','{v}',120000000,7,'paid');
             INSERT INTO payout_items VALUES(1,'{k}','{k}',80000000,7,'paid');
             INSERT INTO slots(nonce,payout_id,fee,status) VALUES(7,1,10000000,'confirmed');
             INSERT INTO share_changes VALUES(400,5500,0);"
        ))
        .unwrap();
        let j = status_json(&c, &conn, false).unwrap();
        // the stored sweep amount shows only while the sweep applies and nothing is in flight
        db::set(&conn, "sweep_now", "1765000001 150000000").unwrap();
        assert!(status_json(&c, &conn, true).unwrap()["terms"]["sweep_now"].is_null());
        let on = Config::parse(&t.replace("include_self=true\n", "").replace("[payout]", "[payout]\nsweep=true"), std::path::Path::new("/tmp/c.toml")).unwrap();
        let terms = status_json(&on, &conn, true).unwrap()["terms"].clone();
        assert_eq!(terms["sweep"], true);
        assert_eq!(terms["sweep_now"], base_units(150000000));
        assert_eq!(terms["sweep_now_at"], 1765000001000i64);
        conn.execute("UPDATE payouts SET status='pending'", []).unwrap();
        assert!(status_json(&on, &conn, true).unwrap()["terms"]["sweep_now"].is_null());
        drop(conn);
        let _ = std::fs::remove_file(&path);
        assert_eq!(j["validator"]["name"], "geops");
        assert_eq!(j["validator"]["network"], "mainnet");
        assert_eq!(j["symbol"], "ARK");
        assert_eq!(j["decimals"], 8);
        assert_eq!(j["live"], false);
        assert_eq!(j["indexed"]["height"], 300);
        assert_eq!(j["indexed"]["at"], (100 + CORE_EPOCH) * 1000);
        assert_eq!(j["terms"]["share_bp"], 8000);
        assert_eq!(j["terms"]["keep_bp"], 2000);
        assert_eq!(j["terms"]["sweep"], false);
        assert_eq!(j["payouts"][0]["sweep"], "0");
        assert_eq!(j["terms"]["keep_address"], k);
        assert_eq!(j["terms"]["at"][0], "12:00");
        assert_eq!(j["pending_terms"][0]["share_bp"], 5500);
        assert_eq!(j["next_payout"]["own_blocks"], 1);
        assert_eq!(j["next_payout"]["blocks_left"], 9);
        assert_eq!(j["last_check"]["at"], 1764999000000i64);
        assert_eq!(j["last_check"]["changes"], 2);
        // unpaid (block 250): 1.6 to voters including the keep address's 0.4, keep 0.4
        assert_eq!(j["unpaid"]["voters"], "160000000");
        assert_eq!(j["unpaid"]["keep"], "40000000");
        assert_eq!(j["blocks"]["count"], 2);
        assert_eq!(j["blocks"]["recent"][0]["height"], 250);
        assert_eq!(j["blocks"]["recent"][0]["at"], (90 + CORE_EPOCH) * 1000);
        assert_eq!(j["blocks"]["recent"][0]["payout"], "160000000");
        assert_eq!(j["blocks"]["recent"][0]["own"], "40000000");
        assert_eq!(j["blocks"]["recent"][0]["kept"], "40000000");
        assert_eq!(j["periods"][0]["status"], "open");
        assert_eq!(j["periods"][0]["blocks"], 1);
        assert_eq!(j["periods"][0]["paid"], "0");
        assert_eq!(j["periods"][1]["payout_id"], 1);
        assert_eq!(j["periods"][1]["from_height"], 101);
        assert_eq!(j["periods"][1]["start"], (50 + CORE_EPOCH) * 1000);
        assert_eq!(j["periods"][1]["expected"], "160000000");
        assert_eq!(j["periods"][1]["own"], "40000000");
        assert_eq!(j["periods"][1]["paid"], "160000000");
        assert!(j["periods"][1].get("owed").is_none());
        assert_eq!(j["periods"][1]["voters"], 1);
        assert_eq!(j["paid"]["count"], 1);
        assert_eq!(j["paid"]["total"], "200000000");
        assert_eq!(j["paid"]["fees"], "10000000");
        // 80/20: 1.6 of the 2 paid went to voters, 0.4 of it to the voting keep address
        assert_eq!(j["payouts"][0]["total"], "200000000");
        assert_eq!(j["payouts"][0]["to_voters"], "160000000");
        assert_eq!(j["payouts"][0]["own"], "40000000");
        assert_eq!(j["payouts"][0]["voters"], 1);
        assert_eq!(j["payouts"][0]["at"], 1764990000000i64);
        assert_eq!(j["settling"], 0);
        assert_eq!(j["in_flight"], 0);
    }
}
