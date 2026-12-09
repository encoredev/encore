use std::sync::Arc;

use rand::Rng;
use rand::seq::SliceRandom;

use crate::connection::ConnCtx;
use crate::db::{SharedState, expire_deadline};
use crate::dispatch::{
    CommandTable, MSG_GT_AND_LT, MSG_INT_OVERFLOW, MSG_INVALID_CURSOR, MSG_INVALID_FLOAT,
    MSG_INVALID_INT, MSG_NUM_FIELDS_INVALID, MSG_NX_AND_XX_GT_LT, MSG_SYNTAX_ERROR, MSG_WRONG_TYPE,
    err_wrong_number,
};
use crate::frame::Frame;
use crate::types::KeyType;

use super::parse_int;

pub fn register(table: &mut CommandTable) {
    table.add("HSET", cmd_hset);
    table.add("HSETNX", cmd_hsetnx);
    table.add("HMSET", cmd_hmset);
    table.add("HGET", cmd_hget);
    table.add("HMGET", cmd_hmget);
    table.add("HDEL", cmd_hdel);
    table.add("HEXISTS", cmd_hexists);
    table.add("HGETALL", cmd_hgetall);
    table.add("HKEYS", cmd_hkeys);
    table.add("HVALS", cmd_hvals);
    table.add("HLEN", cmd_hlen);
    table.add("HINCRBY", cmd_hincrby);
    table.add("HINCRBYFLOAT", cmd_hincrbyfloat);
    table.add("HSTRLEN", cmd_hstrlen);
    table.add("HSCAN", cmd_hscan);
    table.add("HRANDFIELD", cmd_hrandfield);
    // Redis 7.4's, newer than the command table.
    table.add_extra("HEXPIRE", cmd_hexpire, true, -6);
}

/// HSET key field value [field value ...]
fn cmd_hset(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    if args.len().is_multiple_of(2) {
        return Frame::error(err_wrong_number("hset"));
    }

    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let pairs: Vec<(String, Vec<u8>)> = args[1..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| (String::from_utf8_lossy(&c[0]).into_owned(), c[1].clone()))
        .collect();

    let added = db.hash_set(&key, &pairs, now);
    Frame::Integer(added)
}

/// HSETNX key field value
fn cmd_hsetnx(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let field = String::from_utf8_lossy(&args[1]).into_owned();
    let value = args[2].clone();

    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    // Only set if field doesn't exist
    if let Some(hash) = db.hash_keys.get(&key)
        && hash.contains_key(&field)
    {
        return Frame::Integer(0);
    }

    db.hash_set(&key, &[(field, value)], now);
    Frame::Integer(1)
}

/// HMSET key field value [field value ...]
fn cmd_hmset(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    if args.len().is_multiple_of(2) {
        return Frame::error(err_wrong_number("hmset"));
    }

    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let pairs: Vec<(String, Vec<u8>)> = args[1..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| (String::from_utf8_lossy(&c[0]).into_owned(), c[1].clone()))
        .collect();

    db.hash_set(&key, &pairs, now);
    Frame::ok()
}

/// HGET key field
fn cmd_hget(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let field = String::from_utf8_lossy(&args[1]);

    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    match db.hash_get(&key, &field) {
        Some(val) => Frame::Bulk(val.clone().into()),
        None => Frame::Null,
    }
}

/// HMGET key field [field ...]
fn cmd_hmget(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let mut results = Vec::with_capacity(args.len() - 1);
    for arg in &args[1..] {
        let field = String::from_utf8_lossy(arg);
        match db.hash_get(&key, &field) {
            Some(val) => results.push(Frame::Bulk(val.clone().into())),
            None => results.push(Frame::Null),
        }
    }

    Frame::Array(results)
}

/// HDEL key field [field ...]
fn cmd_hdel(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    if !db.keys.contains_key(&key) {
        return Frame::Integer(0);
    }

    let fields: Vec<String> = args[1..]
        .iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();

    let count = db.hash_del(&key, &fields, now);
    Frame::Integer(count)
}

/// HEXISTS key field
fn cmd_hexists(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let field = String::from_utf8_lossy(&args[1]);

    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    match db.hash_get(&key, &field) {
        Some(_) => Frame::Integer(1),
        None => Frame::Integer(0),
    }
}

/// HGETALL key
fn cmd_hgetall(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let fields = db.hash_fields(&key);

    if ctx.resp3 {
        let mut pairs = Vec::with_capacity(fields.len());
        for field in &fields {
            let val = db.hash_get(&key, field).cloned().unwrap_or_default();
            pairs.push((Frame::Bulk(field.clone().into()), Frame::Bulk(val.into())));
        }
        Frame::Map(pairs)
    } else {
        let mut result = Vec::with_capacity(fields.len() * 2);
        for field in &fields {
            result.push(Frame::Bulk(field.clone().into()));
            if let Some(val) = db.hash_get(&key, field) {
                result.push(Frame::Bulk(val.clone().into()));
            }
        }
        Frame::Array(result)
    }
}

/// HKEYS key
fn cmd_hkeys(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let fields = db.hash_fields(&key);
    Frame::Array(fields.into_iter().map(|f| Frame::Bulk(f.into())).collect())
}

/// HVALS key
fn cmd_hvals(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let values = db.hash_values(&key);
    Frame::Array(values.into_iter().map(|v| Frame::Bulk(v.into())).collect())
}

/// HLEN key
fn cmd_hlen(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let len = db.hash_keys.get(key.as_ref()).map(|h| h.len()).unwrap_or(0);
    Frame::Integer(len as i64)
}

/// HINCRBY key field increment
fn cmd_hincrby(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let field = String::from_utf8_lossy(&args[1]).into_owned();
    let delta: i64 = match String::from_utf8_lossy(&args[2]).parse() {
        Ok(n) => n,
        Err(_) => return Frame::error(MSG_INVALID_INT),
    };

    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let current: i64 = match db.hash_get(&key, &field) {
        Some(v) => match String::from_utf8_lossy(v).parse::<i64>() {
            Ok(n) => n,
            Err(_) => return Frame::error(MSG_INVALID_INT),
        },
        None => 0,
    };

    let new_val = match current.checked_add(delta) {
        Some(n) => n,
        None => {
            return Frame::error(MSG_INT_OVERFLOW);
        }
    };

    db.hash_set_keep_ttl(&key, &[(field, new_val.to_string().into_bytes())], now);
    Frame::Integer(new_val)
}

/// HINCRBYFLOAT key field increment
fn cmd_hincrbyfloat(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let field = String::from_utf8_lossy(&args[1]).into_owned();
    let delta_str = String::from_utf8_lossy(&args[2]).into_owned();

    // Validate by parsing as f64
    let delta_f64: f64 = match delta_str.parse() {
        Ok(n) => n,
        Err(_) => return Frame::error(MSG_INVALID_FLOAT),
    };
    if delta_f64.is_nan() || delta_f64.is_infinite() {
        return Frame::error(MSG_INVALID_FLOAT);
    }

    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let current_str = match db.hash_get(&key, &field) {
        Some(v) => {
            let s = String::from_utf8_lossy(v).into_owned();
            if s.parse::<f64>().is_err() {
                return Frame::error(MSG_INVALID_FLOAT);
            }
            s
        }
        None => "0".to_string(),
    };

    let formatted = crate::cmd::string::decimal_add_format(&current_str, &delta_str);
    db.hash_set_keep_ttl(&key, &[(field, formatted.as_bytes().to_vec())], now);
    Frame::Bulk(formatted.into_bytes().into())
}

/// HSTRLEN key field
fn cmd_hstrlen(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let field = String::from_utf8_lossy(&args[1]);

    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    match db.hash_get(&key, &field) {
        Some(val) => Frame::Integer(val.len() as i64),
        None => Frame::Integer(0),
    }
}

/// HSCAN key cursor [MATCH pattern] [COUNT count]
fn cmd_hscan(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]);
    let _cursor: i64 = match parse_int(&args[1]) {
        Some(n) => n,
        None => return Frame::error(MSG_INVALID_CURSOR),
    };

    let opts = match super::parse_scan_opts(&args[2..], false) {
        Ok(o) => o,
        Err(e) => return e,
    };

    let inner = state.lock();
    let db = inner.db(ctx.selected_db);

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let mut fields = db.hash_fields(&key);

    if let Some(ref pat) = opts.pattern {
        fields = crate::keys::match_keys_vec(&fields, pat);
    }

    let mut result = Vec::new();
    for field in &fields {
        result.push(Frame::Bulk(field.clone().into()));
        let val = db.hash_get(&key, field).cloned().unwrap_or_default();
        result.push(Frame::Bulk(val.into()));
    }

    Frame::Array(vec![Frame::Bulk("0".into()), Frame::Array(result)])
}

/// HRANDFIELD key [count [WITHVALUES]]
fn cmd_hrandfield(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    if args.len() > 3 {
        return Frame::error(err_wrong_number("hrandfield"));
    }

    let key = String::from_utf8_lossy(&args[0]);
    let mut count: i64 = 0;
    let mut with_count = false;
    let mut with_values = false;

    if args.len() >= 2 {
        match parse_int(&args[1]) {
            Some(n) => {
                count = n;
                with_count = true;
            }
            None => return Frame::error(MSG_INVALID_INT),
        }
    }
    if args.len() == 3 {
        let opt = String::from_utf8_lossy(&args[2]).to_uppercase();
        if opt == "WITHVALUES" {
            with_values = true;
        } else {
            return Frame::error(MSG_SYNTAX_ERROR);
        }
    }

    let mut inner = state.lock();
    let db = inner.db_mut(ctx.selected_db);

    if !db.keys.contains_key(key.as_ref()) {
        return if with_count {
            Frame::Array(vec![])
        } else {
            Frame::Null
        };
    }

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let mut fields = db.hash_fields(&key);
    if fields.is_empty() {
        return if with_count {
            Frame::Array(vec![])
        } else {
            Frame::Null
        };
    }

    // Collect values before shuffling (avoids borrow issues with inner.rng)
    let field_values: std::collections::HashMap<String, Vec<u8>> = fields
        .iter()
        .map(|f| (f.clone(), db.hash_get(&key, f).cloned().unwrap_or_default()))
        .collect();

    if count < 0 {
        let abs_count = (-count) as usize;
        let mut result = Vec::new();
        for _ in 0..abs_count {
            let idx = inner.rng.random_range(0..fields.len());
            result.push(Frame::Bulk(fields[idx].clone().into()));
            if with_values {
                let val = field_values.get(&fields[idx]).cloned().unwrap_or_default();
                result.push(Frame::Bulk(val.into()));
            }
        }
        return Frame::Array(result);
    }

    fields.shuffle(&mut inner.rng);
    let take = (count as usize).min(fields.len());

    if !with_count {
        return Frame::Bulk(fields[0].clone().into());
    }

    let mut result = Vec::new();
    for f in &fields[..take] {
        result.push(Frame::Bulk(f.clone().into()));
        if with_values {
            let val = field_values.get(f).cloned().unwrap_or_default();
            result.push(Frame::Bulk(val.into()));
        }
    }
    Frame::Array(result)
}

/// HEXPIRE key seconds [NX|XX|GT|LT] FIELDS numfields field [field ...]
fn cmd_hexpire(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let ttl_secs: i64 = match parse_int(&args[1]) {
        Some(n) => n,
        None => return Frame::error(MSG_INVALID_INT),
    };

    let mut nx = false;
    let mut xx = false;
    let mut gt = false;
    let mut lt = false;
    let mut fields: Vec<String> = Vec::new();

    let mut i = 2;
    while i < args.len() {
        let opt = String::from_utf8_lossy(&args[i]).to_uppercase();
        match opt.as_str() {
            "NX" => {
                nx = true;
                i += 1;
            }
            "XX" => {
                xx = true;
                i += 1;
            }
            "GT" => {
                gt = true;
                i += 1;
            }
            "LT" => {
                lt = true;
                i += 1;
            }
            "FIELDS" => {
                i += 1;
                if i >= args.len() {
                    return Frame::error(MSG_NUM_FIELDS_INVALID);
                }
                let num_fields: i64 = match parse_int(&args[i]) {
                    Some(n) => n,
                    None => return Frame::error(MSG_NUM_FIELDS_INVALID),
                };
                if num_fields <= 0 {
                    return Frame::error(MSG_NUM_FIELDS_INVALID);
                }
                i += 1;
                let num_fields = num_fields as usize;
                if i + num_fields > args.len() {
                    return Frame::error("ERR wrong number of arguments");
                }
                for j in 0..num_fields {
                    fields.push(String::from_utf8_lossy(&args[i + j]).into_owned());
                }
                i += num_fields;
            }
            _ => {
                return Frame::error(format!(
                    "ERR unknown argument: {}",
                    String::from_utf8_lossy(&args[i])
                ));
            }
        }
    }

    if gt && lt {
        return Frame::error(MSG_GT_AND_LT);
    }
    if nx && (xx || gt || lt) {
        return Frame::error(MSG_NX_AND_XX_GT_LT);
    }

    if fields.is_empty() {
        return Frame::error(
            "ERR Mandatory argument FIELDS is missing or not at the right position",
        );
    }

    if ttl_secs < 0 {
        return Frame::error("ERR invalid expire time, must be >= 0");
    }
    let mut inner = state.lock();
    let now = inner.effective_now();
    let now_ms = inner.now_ms();
    // Redis keeps a field's deadline in 48 bits.
    let Some(when) = expire_deadline(ttl_secs, 1000, now_ms).filter(|&when| when < 1 << 48) else {
        return Frame::error("ERR invalid expire time in 'hexpire' command");
    };
    let db = inner.db_mut(ctx.selected_db);

    // Key doesn't exist: return -2 for all fields
    if !db.keys.contains_key(&key) {
        return Frame::Array(fields.iter().map(|_| Frame::Integer(-2)).collect());
    }

    if let Some(t) = db.key_type(&key)
        && t != KeyType::Hash
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let mut results = Vec::with_capacity(fields.len());
    for field in &fields {
        let field_exists = db
            .hash_keys
            .get(&key)
            .is_some_and(|h| h.contains_key(field));
        if !field_exists {
            results.push(Frame::Integer(-2));
            continue;
        }

        // A field with no TTL lives forever, longer than any deadline.
        let current = db.field_expiry(&key, field);
        if (nx && current.is_some())
            || (xx && current.is_none())
            || (gt && current.is_none_or(|current| when <= current))
            || (lt && current.is_some_and(|current| when >= current))
        {
            results.push(Frame::Integer(0));
            continue;
        }

        if when <= now_ms {
            db.hash_del(&key, std::slice::from_ref(field), now);
            results.push(Frame::Integer(2));
        } else {
            db.set_field_expiry(&key, field, when);
            results.push(Frame::Integer(1));
        }
    }

    // A passed deadline may have taken the last field, and the hash with it.
    if db.key_type(&key).is_some() {
        db.incr_version(&key, now);
    }
    Frame::Array(results)
}
