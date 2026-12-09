use std::sync::Arc;

use rand::Rng;

use super::parse_int;
use crate::connection::ConnCtx;
use crate::db::{SharedState, expire_deadline};
use crate::dispatch::{
    CommandTable, MSG_DB_INDEX_OUT_OF_RANGE, MSG_INVALID_CURSOR, MSG_INVALID_INT,
    MSG_KEY_NOT_FOUND, MSG_SYNTAX_ERROR, MSG_TIMEOUT_NEGATIVE, err_wrong_number,
};
use crate::frame::Frame;
use crate::types::KeyType;

pub fn register(table: &mut CommandTable) {
    table.add("DEL", cmd_del);
    table.add("UNLINK", cmd_del); // alias
    table.add("EXISTS", cmd_exists);
    table.add("TYPE", cmd_type);
    table.add("RENAME", cmd_rename);
    table.add("RENAMENX", cmd_renamenx);
    table.add("EXPIRE", cmd_expire);
    table.add("EXPIREAT", cmd_expireat);
    table.add("PEXPIRE", cmd_pexpire);
    table.add("PEXPIREAT", cmd_pexpireat);
    table.add("PERSIST", cmd_persist);
    table.add("TTL", cmd_ttl);
    table.add("PTTL", cmd_pttl);
    table.add("KEYS", cmd_keys);
    table.add("SCAN", cmd_scan);
    table.add("TOUCH", cmd_touch);
    table.add("WAIT", cmd_wait);
    table.add("RANDOMKEY", cmd_randomkey);
    table.add("OBJECT", cmd_object);
    table.add("EXPIRETIME", cmd_expiretime);
    table.add("PEXPIRETIME", cmd_pexpiretime);
    table.add("COPY", cmd_copy);
    table.add("MOVE", cmd_move);
    table.add("DUMP", cmd_dump);
    table.add("RESTORE", cmd_restore);
}

/// DEL key [key ...]
fn cmd_del(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);
    let mut count = 0i64;

    for arg in args {
        let key = String::from_utf8_lossy(arg);
        if db.del(&key) {
            count += 1;
        }
    }

    Frame::Integer(count)
}

/// EXISTS key [key ...]
fn cmd_exists(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);
    let mut count = 0i64;

    for arg in args {
        let key = String::from_utf8_lossy(arg);
        if db.exists(&key, now) {
            count += 1;
        }
    }

    Frame::Integer(count)
}

/// TYPE key
fn cmd_type(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    let t = match db.key_type(&key) {
        Some(t) => t.as_str(),
        None => "none",
    };
    Frame::Simple(t.to_owned())
}

/// RENAME key newkey
fn cmd_rename(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let from = String::from_utf8_lossy(&args[0]).into_owned();
    let to = String::from_utf8_lossy(&args[1]).into_owned();

    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if !db.keys.contains_key(&from) {
        return Frame::error(MSG_KEY_NOT_FOUND);
    }

    db.rename(&from, &to, now);
    Frame::ok()
}

/// RENAMENX key newkey
fn cmd_renamenx(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let from = String::from_utf8_lossy(&args[0]).into_owned();
    let to = String::from_utf8_lossy(&args[1]).into_owned();

    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if !db.keys.contains_key(&from) {
        return Frame::error(MSG_KEY_NOT_FOUND);
    }

    if db.keys.contains_key(&to) {
        return Frame::Integer(0);
    }

    db.rename(&from, &to, now);
    Frame::Integer(1)
}

/// EXPIRE key seconds [NX|XX|GT|LT]
fn cmd_expire(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    expire_impl(state, ctx, args, "expire", 1000, false)
}

/// EXPIREAT key timestamp [NX|XX|GT|LT]
fn cmd_expireat(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    expire_impl(state, ctx, args, "expireat", 1000, true)
}

/// PEXPIRE key milliseconds [NX|XX|GT|LT]
fn cmd_pexpire(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    expire_impl(state, ctx, args, "pexpire", 1, false)
}

/// PEXPIREAT key timestamp-ms [NX|XX|GT|LT]
fn cmd_pexpireat(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    expire_impl(state, ctx, args, "pexpireat", 1, true)
}

/// The EXPIRE family: `args[1]` is in units of `unit_ms` milliseconds, from
/// now or, if `absolute`, from the Unix epoch.
fn expire_impl(
    state: &Arc<SharedState>,
    ctx: &mut ConnCtx,
    args: &[Vec<u8>],
    cmd: &str,
    unit_ms: i64,
    absolute: bool,
) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let value: i64 = match parse_int(&args[1]) {
        Some(n) => n,
        None => return Frame::error(MSG_INVALID_INT),
    };

    // Parse optional flags (multiple can be combined, e.g. GT XX)
    let mut nx = false;
    let mut xx = false;
    let mut gt = false;
    let mut lt = false;

    for arg in &args[2..] {
        let flag = String::from_utf8_lossy(arg);
        match flag.to_uppercase().as_str() {
            "NX" => nx = true,
            "XX" => xx = true,
            "GT" => gt = true,
            "LT" => lt = true,
            _ => return Frame::error(format!("ERR Unsupported option {}", flag)),
        }
    }

    // NX is incompatible with GT/LT; GT and LT are mutually exclusive
    if nx && (gt || lt) {
        return Frame::error("ERR NX and XX, GT or LT options at the same time are not compatible");
    }
    if gt && lt {
        return Frame::error("ERR GT and LT options at the same time are not compatible");
    }

    let mut inner = state.lock();
    let now = inner.effective_now();
    let now_ms = inner.now_ms();
    let Some(when) = expire_deadline(value, unit_ms, if absolute { 0 } else { now_ms }) else {
        return Frame::error(format!("ERR invalid expire time in '{cmd}' command"));
    };
    let db = inner.db_mut(ctx.selected_db);

    if !db.keys.contains_key(&key) {
        return Frame::Integer(0);
    }

    // A key with no TTL lives forever, longer than any deadline.
    let current = db.expiry(&key);
    if (nx && current.is_some())
        || (xx && current.is_none())
        || (gt && current.is_none_or(|current| when <= current))
        || (lt && current.is_some_and(|current| when >= current))
    {
        return Frame::Integer(0);
    }

    if when <= now_ms {
        db.del(&key);
    } else {
        db.set_expiry(&key, when);
        db.incr_version(&key, now);
    }
    Frame::Integer(1)
}

/// PERSIST key
fn cmd_persist(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if !db.keys.contains_key(&key) {
        return Frame::Integer(0);
    }

    if db.persist(&key) {
        db.incr_version(&key, now);
        Frame::Integer(1)
    } else {
        Frame::Integer(0)
    }
}

/// TTL key
fn cmd_ttl(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    ttl_impl(state, ctx, args, false, false)
}

/// PTTL key
fn cmd_pttl(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    ttl_impl(state, ctx, args, true, false)
}

/// TTL and its kin: what is left of the key's TTL or, if `absolute`, its
/// deadline, in milliseconds if `ms` and otherwise rounded to seconds.
fn ttl_impl(
    state: &Arc<SharedState>,
    ctx: &mut ConnCtx,
    args: &[Vec<u8>],
    ms: bool,
    absolute: bool,
) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let inner = state.lock();
    let now_ms = inner.now_ms();
    let db = inner.db(ctx.selected_db);

    if !db.keys.contains_key(key.as_ref()) {
        return Frame::Integer(-2);
    }
    let Some(when) = db.expiry(&key) else {
        return Frame::Integer(-1);
    };
    let left = if absolute { when } else { when - now_ms }.max(0);
    Frame::Integer(if ms { left } else { (left + 500) / 1000 })
}

/// KEYS pattern
fn cmd_keys(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let pattern = String::from_utf8_lossy(&args[0]);
    let inner = state.lock();
    let db = inner.db(ctx.selected_db);

    let all_keys = db.all_keys();
    let matched = match_keys(&all_keys, &pattern);

    Frame::Array(matched.into_iter().map(|k| Frame::Bulk(k.into())).collect())
}

/// SCAN cursor [MATCH pattern] [COUNT count] [TYPE type]
fn cmd_scan(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let cursor: i64 = match parse_int(&args[0]) {
        Some(n) => n,
        None => return Frame::error(MSG_INVALID_CURSOR),
    };

    let opts = match super::parse_scan_opts(&args[1..], true) {
        Ok(o) => o,
        Err(e) => return e,
    };

    let inner = state.lock();
    let db = inner.db(ctx.selected_db);

    let mut all_keys = db.all_keys();

    // Filter by type
    if let Some(ref tf) = opts.type_filter {
        all_keys.retain(|k| {
            db.key_type(k)
                .map(|t| t.as_str() == tf.as_str())
                .unwrap_or(false)
        });
    }

    // Filter by pattern
    let matched = if let Some(ref pat) = opts.pattern {
        match_keys(&all_keys, pat)
    } else {
        all_keys
    };

    // Simple implementation: return all results at once, no real cursor pagination
    if cursor != 0 {
        return Frame::Array(vec![Frame::Bulk("0".into()), Frame::Array(vec![])]);
    }

    Frame::Array(vec![
        Frame::Bulk("0".into()),
        Frame::Array(matched.into_iter().map(|k| Frame::Bulk(k.into())).collect()),
    ])
}

/// TOUCH key [key ...]
fn cmd_touch(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let inner = state.lock();
    let db = inner.db(ctx.selected_db);
    let mut count = 0i64;

    for arg in args {
        let key = String::from_utf8_lossy(arg);
        if db.keys.contains_key(key.as_ref()) {
            count += 1;
        }
    }

    Frame::Integer(count)
}

/// WAIT numreplicas timeout — always returns 0 (standalone)
fn cmd_wait(_state: &Arc<SharedState>, _ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let _replicas: i64 = match parse_int(&args[0]) {
        Some(n) if n >= 0 => n,
        _ => return Frame::error(MSG_INVALID_INT),
    };
    let timeout: i64 = match parse_int(&args[1]) {
        Some(n) => n,
        None => return Frame::error(MSG_INVALID_INT),
    };
    if timeout < 0 {
        return Frame::error(MSG_TIMEOUT_NEGATIVE);
    }

    Frame::Integer(0)
}

/// RANDOMKEY
fn cmd_randomkey(state: &Arc<SharedState>, ctx: &mut ConnCtx, _args: &[Vec<u8>]) -> Frame {
    let mut inner = state.lock();
    let key_count = inner.db(ctx.selected_db).keys.len();

    if key_count == 0 {
        return Frame::Null;
    }

    let idx = inner.rng.random_range(0..key_count);
    let key = inner
        .db(ctx.selected_db)
        .keys
        .keys()
        .nth(idx)
        .unwrap()
        .clone();
    Frame::Bulk(key.into())
}

/// OBJECT subcommand ...
fn cmd_object(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let sub = String::from_utf8_lossy(&args[0]).to_uppercase();
    match sub.as_str() {
        "HELP" => Frame::Array(vec![Frame::Bulk("OBJECT subcommand [arguments]".into())]),
        "ENCODING" => {
            if args.len() != 2 {
                return Frame::error(err_wrong_number("object|encoding"));
            }
            let key = String::from_utf8_lossy(&args[1]);
            let mut inner = state.lock();
            let db = inner.db_mut(ctx.selected_db);
            if !db.keys.contains_key(key.as_ref()) {
                return Frame::error(MSG_KEY_NOT_FOUND);
            }
            // Stub: always return "raw"
            Frame::Bulk("raw".into())
        }
        "IDLETIME" => {
            if args.len() != 2 {
                return Frame::error(err_wrong_number("object|idletime"));
            }
            let key = String::from_utf8_lossy(&args[1]);
            let mut inner = state.lock();
            let db = inner.db_mut(ctx.selected_db);
            if !db.keys.contains_key(key.as_ref()) {
                return Frame::error(MSG_KEY_NOT_FOUND);
            }
            Frame::Integer(0)
        }
        "REFCOUNT" => {
            if args.len() != 2 {
                return Frame::error(err_wrong_number("object|refcount"));
            }
            let key = String::from_utf8_lossy(&args[1]);
            let mut inner = state.lock();
            let db = inner.db_mut(ctx.selected_db);
            if !db.keys.contains_key(key.as_ref()) {
                return Frame::error(MSG_KEY_NOT_FOUND);
            }
            Frame::Integer(1)
        }
        "FREQ" => {
            if args.len() != 2 {
                return Frame::error(err_wrong_number("object|freq"));
            }
            let key = String::from_utf8_lossy(&args[1]);
            let mut inner = state.lock();
            let db = inner.db_mut(ctx.selected_db);
            if !db.keys.contains_key(key.as_ref()) {
                return Frame::error(MSG_KEY_NOT_FOUND);
            }
            Frame::Integer(0)
        }
        _ => Frame::error(format!(
            "ERR unknown subcommand or wrong number of arguments for 'object|{}' command",
            sub.to_lowercase()
        )),
    }
}

/// EXPIRETIME key
fn cmd_expiretime(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    ttl_impl(state, ctx, args, false, true)
}

/// PEXPIRETIME key
fn cmd_pexpiretime(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    ttl_impl(state, ctx, args, true, true)
}

/// COPY source destination [DB db] [REPLACE]
fn cmd_copy(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let src = String::from_utf8_lossy(&args[0]).into_owned();
    let dst = String::from_utf8_lossy(&args[1]).into_owned();
    let mut dest_db = ctx.selected_db;
    let mut replace = false;

    let mut i = 2;
    while i < args.len() {
        let opt = String::from_utf8_lossy(&args[i]).to_uppercase();
        match opt.as_str() {
            "DB" | "DESTINATION" => {
                i += 1;
                if i >= args.len() {
                    return Frame::error(MSG_SYNTAX_ERROR);
                }
                match parse_int(&args[i]) {
                    Some(n) if n >= 0 => dest_db = n as usize,
                    Some(_) => return Frame::error(MSG_DB_INDEX_OUT_OF_RANGE),
                    None => return Frame::error(MSG_INVALID_INT),
                }
            }
            "REPLACE" => replace = true,
            _ => return Frame::error(MSG_SYNTAX_ERROR),
        }
        i += 1;
    }

    let mut inner = state.lock();
    let now = inner.effective_now();

    // COPY to self on same DB: error (checked before key existence)
    if ctx.selected_db == dest_db && src == dst {
        return Frame::error("ERR source and destination objects are the same");
    }

    // Check source exists
    {
        let src_db = inner.db_mut(ctx.selected_db);
        if !src_db.keys.contains_key(&src) {
            return Frame::Integer(0);
        }
    }

    // Check destination
    {
        let dst_db = inner.db_mut(dest_db);
        if dst_db.keys.contains_key(&dst) && !replace {
            return Frame::Integer(0);
        }
        if replace {
            dst_db.del(&dst);
        }
    }

    if ctx.selected_db == dest_db {
        // Same DB: use copy_key
        let db = inner.db_mut(ctx.selected_db);
        db.copy_key(&src, &dst, now);
    } else {
        // Cross-DB copy: manually clone data
        let key_type = *inner.db(ctx.selected_db).keys.get(&src).unwrap();
        let expiry = inner.db(ctx.selected_db).expiry(&src);

        match key_type {
            KeyType::String => {
                let val = inner.db(ctx.selected_db).string_keys.get(&src).cloned();
                if let Some(v) = val {
                    inner.db_mut(dest_db).string_set(&dst, v, now);
                }
            }
            KeyType::Hash => {
                let val = inner.db(ctx.selected_db).hash_keys.get(&src).cloned();
                if let Some(v) = val {
                    inner
                        .db_mut(dest_db)
                        .keys
                        .insert(dst.clone(), KeyType::Hash);
                    inner.db_mut(dest_db).hash_keys.insert(dst.clone(), v);
                    inner.db_mut(dest_db).incr_version(&dst, now);
                }
            }
            KeyType::List => {
                let val = inner.db(ctx.selected_db).list_keys.get(&src).cloned();
                if let Some(v) = val {
                    inner
                        .db_mut(dest_db)
                        .keys
                        .insert(dst.clone(), KeyType::List);
                    inner.db_mut(dest_db).list_keys.insert(dst.clone(), v);
                    inner.db_mut(dest_db).incr_version(&dst, now);
                }
            }
            KeyType::Set => {
                let val = inner.db(ctx.selected_db).set_keys.get(&src).cloned();
                if let Some(v) = val {
                    inner.db_mut(dest_db).set_set(&dst, v, now);
                }
            }
            KeyType::SortedSet => {
                let val = inner.db(ctx.selected_db).sorted_set_keys.get(&src).cloned();
                if let Some(v) = val {
                    inner.db_mut(dest_db).sset_set(&dst, v, now);
                }
            }
            KeyType::Stream => {
                let val = inner.db(ctx.selected_db).stream_keys.get(&src).cloned();
                if let Some(v) = val {
                    inner
                        .db_mut(dest_db)
                        .keys
                        .insert(dst.clone(), KeyType::Stream);
                    inner.db_mut(dest_db).stream_keys.insert(dst.clone(), v);
                    inner.db_mut(dest_db).incr_version(&dst, now);
                }
            }
            KeyType::HyperLogLog => {
                let val = inner.db(ctx.selected_db).hll_keys.get(&src).cloned();
                if let Some(v) = val {
                    inner
                        .db_mut(dest_db)
                        .keys
                        .insert(dst.clone(), KeyType::HyperLogLog);
                    inner.db_mut(dest_db).hll_keys.insert(dst.clone(), v);
                    inner.db_mut(dest_db).incr_version(&dst, now);
                }
            }
        }

        if let Some(when) = expiry {
            inner.db_mut(dest_db).set_expiry(&dst, when);
        }
    }

    Frame::Integer(1)
}

/// MOVE key db
fn cmd_move(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let target_db = match parse_int(&args[1]) {
        Some(n) if n >= 0 => n as usize,
        _ => return Frame::error(MSG_DB_INDEX_OUT_OF_RANGE),
    };

    if target_db == ctx.selected_db {
        return Frame::error("ERR source and destination objects are the same");
    }

    let mut inner = state.lock();
    let now = inner.effective_now();

    // Check source exists
    {
        let src_db = inner.db_mut(ctx.selected_db);
        if !src_db.keys.contains_key(&key) {
            return Frame::Integer(0);
        }
    }

    // Check target doesn't have the key
    {
        let dst_db = inner.db_mut(target_db);
        if dst_db.keys.contains_key(&key) {
            return Frame::Integer(0);
        }
    }

    // Copy to target, then delete from source
    let key_type = *inner.db(ctx.selected_db).keys.get(&key).unwrap();
    let expiry = inner.db(ctx.selected_db).expiry(&key);

    match key_type {
        KeyType::String => {
            let val = inner.db(ctx.selected_db).string_keys.get(&key).cloned();
            if let Some(v) = val {
                inner.db_mut(target_db).string_set(&key, v, now);
            }
        }
        KeyType::Hash => {
            let val = inner.db(ctx.selected_db).hash_keys.get(&key).cloned();
            if let Some(v) = val {
                inner
                    .db_mut(target_db)
                    .keys
                    .insert(key.clone(), KeyType::Hash);
                inner.db_mut(target_db).hash_keys.insert(key.clone(), v);
                inner.db_mut(target_db).incr_version(&key, now);
            }
        }
        KeyType::List => {
            let val = inner.db(ctx.selected_db).list_keys.get(&key).cloned();
            if let Some(v) = val {
                inner
                    .db_mut(target_db)
                    .keys
                    .insert(key.clone(), KeyType::List);
                inner.db_mut(target_db).list_keys.insert(key.clone(), v);
                inner.db_mut(target_db).incr_version(&key, now);
            }
        }
        KeyType::Set => {
            let val = inner.db(ctx.selected_db).set_keys.get(&key).cloned();
            if let Some(v) = val {
                inner.db_mut(target_db).set_set(&key, v, now);
            }
        }
        KeyType::SortedSet => {
            let val = inner.db(ctx.selected_db).sorted_set_keys.get(&key).cloned();
            if let Some(v) = val {
                inner.db_mut(target_db).sset_set(&key, v, now);
            }
        }
        KeyType::Stream => {
            let val = inner.db(ctx.selected_db).stream_keys.get(&key).cloned();
            if let Some(v) = val {
                inner
                    .db_mut(target_db)
                    .keys
                    .insert(key.clone(), KeyType::Stream);
                inner.db_mut(target_db).stream_keys.insert(key.clone(), v);
                inner.db_mut(target_db).incr_version(&key, now);
            }
        }
        KeyType::HyperLogLog => {
            let val = inner.db(ctx.selected_db).hll_keys.get(&key).cloned();
            if let Some(v) = val {
                inner
                    .db_mut(target_db)
                    .keys
                    .insert(key.clone(), KeyType::HyperLogLog);
                inner.db_mut(target_db).hll_keys.insert(key.clone(), v);
                inner.db_mut(target_db).incr_version(&key, now);
            }
        }
    }

    if let Some(when) = expiry {
        inner.db_mut(target_db).set_expiry(&key, when);
    }

    // Delete from source
    inner.db_mut(ctx.selected_db).del(&key);
    Frame::Integer(1)
}

/// DUMP key — stub: returns raw string value or null
fn cmd_dump(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if !db.keys.contains_key(key.as_ref()) {
        return Frame::Null;
    }

    // Stub: only dump string values
    match db.key_type(&key) {
        Some(KeyType::String) => match db.string_get(&key) {
            Some(val) => Frame::Bulk(val.clone().into()),
            None => Frame::Null,
        },
        _ => Frame::Null,
    }
}

/// RESTORE key ttl serialized-value [REPLACE]
fn cmd_restore(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let ttl_ms: i64 = match parse_int(&args[1]) {
        Some(n) => n,
        None => return Frame::error(MSG_INVALID_INT),
    };
    let value = args[2].clone();

    let mut replace = false;
    for arg in &args[3..] {
        let opt = String::from_utf8_lossy(arg).to_uppercase();
        if opt == "REPLACE" {
            replace = true;
        }
    }

    let mut inner = state.lock();
    let now = inner.effective_now();
    let now_ms = inner.now_ms();
    let db = inner.db_mut(ctx.selected_db);

    if db.keys.contains_key(&key) {
        if !replace {
            return Frame::error("BUSYKEY Target key name already exists.");
        }
        db.del(&key);
    }

    // Stub: store as string value
    db.string_set(&key, value, now);

    if ttl_ms > 0 {
        db.set_expiry(&key, now_ms.saturating_add(ttl_ms));
    }

    Frame::ok()
}

// ── Pattern matching ─────────────────────────────────────────────────

/// Match keys against a glob-style pattern (like Redis KEYS/SCAN).
fn match_keys(keys: &[String], pattern: &str) -> Vec<String> {
    if pattern == "*" {
        return keys.to_vec();
    }

    keys.iter()
        .filter(|k| crate::keys::glob_match(pattern, k))
        .cloned()
        .collect()
}
