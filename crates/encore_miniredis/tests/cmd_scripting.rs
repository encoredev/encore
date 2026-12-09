mod helpers;
use helpers::*;

// ── EVAL basic ───────────────────────────────────────────────────────

#[tokio::test]
async fn test_eval_return_string() {
    let (_m, mut c) = start().await;

    must_str!(c, "EVAL", "return 'hello'", "0"; "hello");
}

#[tokio::test]
async fn test_eval_return_number() {
    let (_m, mut c) = start().await;

    must_int!(c, "EVAL", "return 42", "0"; 42);
}

#[tokio::test]
async fn test_eval_return_true() {
    let (_m, mut c) = start().await;

    must_int!(c, "EVAL", "return true", "0"; 1);
}

#[tokio::test]
async fn test_eval_return_false() {
    let (_m, mut c) = start().await;

    must_nil!(c, "EVAL", "return false", "0");
}

#[tokio::test]
async fn test_eval_return_nil() {
    let (_m, mut c) = start().await;

    must_nil!(c, "EVAL", "return nil", "0");
}

#[tokio::test]
async fn test_eval_return_table() {
    let (_m, mut c) = start().await;

    let result: Vec<String> = redis::cmd("EVAL")
        .arg("return {'a', 'b', 'c'}")
        .arg("0")
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(result, vec!["a", "b", "c"]);
}

// ── KEYS and ARGV ────────────────────────────────────────────────────

#[tokio::test]
async fn test_eval_keys_argv() {
    let (_m, mut c) = start().await;

    // KEYS[1] = "mykey", ARGV[1] = "myval"
    must_str!(c, "EVAL", "return KEYS[1]", "1", "mykey", "myval"; "mykey");
    must_str!(c, "EVAL", "return ARGV[1]", "1", "mykey", "myval"; "myval");
}

#[tokio::test]
async fn test_eval_multiple_keys() {
    let (_m, mut c) = start().await;

    must_str!(c, "EVAL", "return KEYS[2]", "2", "k1", "k2"; "k2");
}

// ── redis.call() ─────────────────────────────────────────────────────

#[tokio::test]
async fn test_eval_redis_call_set_get() {
    let (_m, mut c) = start().await;

    // Use redis.call to SET and GET
    let script = r#"
        redis.call('SET', KEYS[1], ARGV[1])
        return redis.call('GET', KEYS[1])
    "#;
    must_str!(c, "EVAL", script, "1", "foo", "bar"; "bar");

    // Verify the value persists
    must_str!(c, "GET", "foo"; "bar");
}

#[tokio::test]
async fn test_eval_redis_call_incr() {
    let (_m, mut c) = start().await;

    must_ok!(c, "SET", "counter", "10");

    let script = "return redis.call('INCR', KEYS[1])";
    must_int!(c, "EVAL", script, "1", "counter"; 11);
}

#[tokio::test]
async fn test_eval_redis_call_multiple() {
    let (_m, mut c) = start().await;

    let script = r#"
        redis.call('SET', 'k1', 'v1')
        redis.call('SET', 'k2', 'v2')
        return redis.call('MGET', 'k1', 'k2')
    "#;
    let result: Vec<String> = redis::cmd("EVAL")
        .arg(script)
        .arg("0")
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(result, vec!["v1", "v2"]);
}

// ── redis.pcall() ────────────────────────────────────────────────────

#[tokio::test]
async fn test_eval_pcall_error() {
    let (_m, mut c) = start().await;

    // pcall catches errors
    let script = r#"
        local ok, err = pcall(function()
            return redis.call('NOSUCHCOMMAND')
        end)
        if ok then
            return 'no error'
        else
            return 'got error'
        end
    "#;
    must_str!(c, "EVAL", script, "0"; "got error");
}

#[tokio::test]
async fn test_eval_redis_pcall() {
    let (_m, mut c) = start().await;

    // redis.pcall returns error as table
    let script = r#"
        local res = redis.pcall('SET', 'key')
        if res.err then
            return 'error: ' .. res.err
        end
        return 'no error'
    "#;
    let result: String = redis::cmd("EVAL")
        .arg(script)
        .arg("0")
        .query_async(&mut c)
        .await
        .unwrap();
    assert!(
        result.starts_with("error: "),
        "expected error prefix, got: {}",
        result
    );
}

// ── redis.error_reply() / redis.status_reply() ──────────────────────

#[tokio::test]
async fn test_eval_error_reply() {
    let (_m, mut c) = start().await;

    must_fail!(c, "EVAL", "return redis.error_reply('MY_ERR custom error')", "0"; "MY_ERR");
}

#[tokio::test]
async fn test_eval_status_reply() {
    let (_m, mut c) = start().await;

    must_str!(c, "EVAL", "return redis.status_reply('PONG')", "0"; "PONG");
}

// ── redis.sha1hex() ──────────────────────────────────────────────────

#[tokio::test]
async fn test_eval_sha1hex() {
    let (_m, mut c) = start().await;

    // SHA1 of empty string = da39a3ee5e6b4b0d3255bfef95601890afd80709
    must_str!(c, "EVAL", "return redis.sha1hex('')", "0"; "da39a3ee5e6b4b0d3255bfef95601890afd80709");
}

// ── EVALSHA ──────────────────────────────────────────────────────────

#[tokio::test]
async fn test_evalsha_basic() {
    let (_m, mut c) = start().await;

    // Load a script via EVAL first (caches it)
    must_int!(c, "EVAL", "return 42", "0"; 42);

    // Now get the SHA and use EVALSHA
    let sha: String = redis::cmd("SCRIPT")
        .arg("LOAD")
        .arg("return 42")
        .query_async(&mut c)
        .await
        .unwrap();

    must_int!(c, "EVALSHA", &sha, "0"; 42);
}

#[tokio::test]
async fn test_evalsha_not_found() {
    let (_m, mut c) = start().await;

    must_fail!(c, "EVALSHA", "deadbeef", "0"; "No matching script");
}

// ── SCRIPT LOAD / EXISTS / FLUSH ─────────────────────────────────────

#[tokio::test]
async fn test_script_load() {
    let (_m, mut c) = start().await;

    let sha: String = redis::cmd("SCRIPT")
        .arg("LOAD")
        .arg("return 'loaded'")
        .query_async(&mut c)
        .await
        .unwrap();

    // SHA should be a 40-char hex string
    assert_eq!(sha.len(), 40);

    // EVALSHA should work now
    must_str!(c, "EVALSHA", &sha, "0"; "loaded");
}

#[tokio::test]
async fn test_script_exists() {
    let (_m, mut c) = start().await;

    let sha: String = redis::cmd("SCRIPT")
        .arg("LOAD")
        .arg("return 1")
        .query_async(&mut c)
        .await
        .unwrap();

    // EXISTS should find it
    let result: Vec<i64> = redis::cmd("SCRIPT")
        .arg("EXISTS")
        .arg(&sha)
        .arg("deadbeef")
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(result, vec![1, 0]);
}

#[tokio::test]
async fn test_script_flush() {
    let (_m, mut c) = start().await;

    let sha: String = redis::cmd("SCRIPT")
        .arg("LOAD")
        .arg("return 1")
        .query_async(&mut c)
        .await
        .unwrap();

    // Flush all scripts
    must_ok!(c, "SCRIPT", "FLUSH");

    // Should no longer exist
    let result: Vec<i64> = redis::cmd("SCRIPT")
        .arg("EXISTS")
        .arg(&sha)
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(result, vec![0]);
}

#[tokio::test]
async fn test_script_flush_sync() {
    let (_m, mut c) = start().await;

    must_ok!(c, "SCRIPT", "FLUSH", "SYNC");
}

// ── Error handling ───────────────────────────────────────────────────

#[tokio::test]
async fn test_eval_errors() {
    let (_m, mut c) = start().await;

    // Wrong number of args
    must_fail!(c, "EVAL"; "wrong number of arguments");
    must_fail!(c, "EVAL", "return 1"; "wrong number of arguments");

    // Invalid numkeys
    must_fail!(c, "EVAL", "return 1", "abc"; "not an integer");

    // Negative numkeys
    must_fail!(c, "EVAL", "return 1", "-1"; "negative");

    // numkeys > remaining args
    must_fail!(c, "EVAL", "return 1", "2", "key1"; "greater than number of args");
}

#[tokio::test]
async fn test_eval_syntax_error() {
    let (_m, mut c) = start().await;

    must_fail!(c, "EVAL", "this is not valid lua!!", "0"; "Error compiling script");
}

#[tokio::test]
async fn test_eval_runtime_error() {
    let (_m, mut c) = start().await;

    // redis.call with wrong type should propagate error
    must_ok!(c, "SET", "str", "value");
    must_fail!(c, "EVAL", "return redis.call('LPUSH', 'str', 'v')", "0"; "WRONGTYPE");
}

// ── Script using various data types ──────────────────────────────────

#[tokio::test]
async fn test_eval_with_hash() {
    let (_m, mut c) = start().await;

    let script = r#"
        redis.call('HSET', KEYS[1], 'field1', 'val1')
        redis.call('HSET', KEYS[1], 'field2', 'val2')
        return redis.call('HGET', KEYS[1], 'field1')
    "#;
    must_str!(c, "EVAL", script, "1", "myhash"; "val1");
}

#[tokio::test]
async fn test_eval_with_list() {
    let (_m, mut c) = start().await;

    let script = r#"
        redis.call('RPUSH', KEYS[1], 'a', 'b', 'c')
        return redis.call('LLEN', KEYS[1])
    "#;
    must_int!(c, "EVAL", script, "1", "mylist"; 3);
}

// ── SCRIPT subcommand errors ─────────────────────────────────────────

#[tokio::test]
async fn test_script_errors() {
    let (_m, mut c) = start().await;

    must_fail!(c, "SCRIPT"; "wrong number of arguments");
    must_fail!(c, "SCRIPT", "NOSUCHSUB"; "unknown subcommand");
    must_fail!(c, "SCRIPT", "LOAD"; "wrong number of arguments");
    must_fail!(c, "SCRIPT", "EXISTS"; "wrong number of arguments");
}

// ── EVAL_RO / EVALSHA_RO ─────────────────────────────────────────────

#[tokio::test]
async fn test_eval_ro_read() {
    let (_m, mut c) = start().await;

    must_ok!(c, "SET", "k", "v");

    // Read-only should allow reads
    must_str!(c, "EVAL_RO", "return redis.call('GET', KEYS[1])", "1", "k"; "v");
}

#[tokio::test]
async fn test_eval_ro_write_blocked() {
    let (_m, mut c) = start().await;

    // Read-only should block writes
    must_fail!(c, "EVAL_RO", "return redis.call('SET', 'k', 'v')", "0"; "Write commands are not allowed");
}

#[tokio::test]
async fn test_eval_ro_may_replicate_blocked() {
    let (_m, mut c) = start().await;

    // PFCOUNT may write a cached cardinality, so Redis refuses it in a
    // read-only script as it does a write.
    must_fail!(c, "EVAL_RO", "return redis.call('PFCOUNT', 'h')", "0"; "Write commands are not allowed");
    // A subcommand's flags are what count.
    must_fail!(c, "EVAL_RO", "return redis.call('XGROUP', 'CREATE', 's', 'g', '$', 'MKSTREAM')", "0"; "Write commands are not allowed");
}

#[tokio::test]
async fn test_eval_noscript_commands_blocked() {
    let (_m, mut c) = start().await;

    // What Redis flags `noscript`, subcommands included.
    for call in [
        "return redis.call('HELLO')",
        "return redis.call('CLIENT', 'ID')",
        "return redis.call('EXEC')",
    ] {
        must_fail!(c, "EVAL", call, "0"; "not allowed from script");
    }
}

// ── EVALSHA_RO ───────────────────────────────────────────────────────

#[tokio::test]
async fn test_evalsha_ro_read() {
    let (_m, mut c) = start().await;

    let script = "return redis.call('GET', KEYS[1])";
    let sha: String = redis::cmd("SCRIPT")
        .arg("LOAD")
        .arg(script)
        .query_async(&mut c)
        .await
        .unwrap();

    must_ok!(c, "SET", "readonly", "foo");

    // Read-only should allow reads
    must_str!(c, "EVALSHA_RO", &sha, "1", "readonly"; "foo");
}

#[tokio::test]
async fn test_evalsha_ro_write_blocked() {
    let (_m, mut c) = start().await;

    let write_script = "return redis.call('SET', KEYS[1], ARGV[1])";
    let sha: String = redis::cmd("SCRIPT")
        .arg("LOAD")
        .arg(write_script)
        .query_async(&mut c)
        .await
        .unwrap();

    // Read-only should block writes
    must_fail!(c, "EVALSHA_RO", &sha, "1", "key1", "value1"; "Write commands are not allowed");
}

// ── redis.call() error cases ─────────────────────────────────────────

#[tokio::test]
async fn test_eval_call_errors() {
    let (_m, mut c) = start().await;

    // redis.call() with no args
    must_fail!(c, "EVAL", "redis.call()", "0"; "Please specify at least one argument");

    // redis.call with table arg
    must_fail!(c, "EVAL", "redis.call({})", "0"; "must be strings or integers");

    // redis.call with number arg (number as command name is treated as string "1")
    must_fail!(c, "EVAL", "redis.call(1)", "0"; "Unknown Redis command");
}

// ── redis.log() ──────────────────────────────────────────────────────

#[tokio::test]
async fn test_eval_log() {
    let (_m, mut c) = start().await;

    // redis.log should succeed and return nil
    must_nil!(c, "EVAL", "redis.log(redis.LOG_NOTICE, 'hello')", "0");
}

// ── redis.replicate_commands() / redis.set_repl() ────────────────────

#[tokio::test]
async fn test_eval_replicate_commands() {
    let (_m, mut c) = start().await;

    // replicate_commands returns true (always enabled)
    must_int!(c, "EVAL", "return redis.replicate_commands()", "0"; 1);
}

#[tokio::test]
async fn test_eval_set_repl() {
    let (_m, mut c) = start().await;

    // set_repl is a no-op, takes an integer argument
    must_nil!(c, "EVAL", "redis.set_repl(0)", "0");
}

// ── cmsgpack ─────────────────────────────────────────────────────────

#[tokio::test]
async fn test_cmsgpack_roundtrip_types() {
    let (_m, mut c) = start().await;

    // every scalar survives a pack/unpack round trip
    must_int!(c, "EVAL", "return cmsgpack.unpack(cmsgpack.pack(42))", "0"; 42);
    must_int!(c, "EVAL", "return cmsgpack.unpack(cmsgpack.pack(-7))", "0"; -7);
    must_str!(c, "EVAL", "return cmsgpack.unpack(cmsgpack.pack('hi'))", "0"; "hi");
    must_int!(c, "EVAL", "if cmsgpack.unpack(cmsgpack.pack(true)) then return 1 else return 0 end", "0"; 1);
    must_int!(c, "EVAL", "local v = cmsgpack.unpack(cmsgpack.pack(nil)) if v == nil then return 1 else return 0 end", "0"; 1);
    must_int!(c, "EVAL", "return cmsgpack.unpack(cmsgpack.pack(1000000))", "0"; 1000000);
}

#[tokio::test]
async fn test_cmsgpack_array_and_map() {
    let (_m, mut c) = start().await;

    must_int!(c, "EVAL", "local t = cmsgpack.unpack(cmsgpack.pack({10, 20, 30})) return t[1] + t[2] + t[3]", "0"; 60);
    must_str!(c, "EVAL", "local t = cmsgpack.unpack(cmsgpack.pack({a = 'x'})) return t.a", "0"; "x");
    // nested, as BullMQ's opts are
    must_str!(c, "EVAL", "local t = cmsgpack.unpack(cmsgpack.pack({{k = 'deep'}})) return t[1].k", "0"; "deep");
}

#[tokio::test]
async fn test_cmsgpack_unpack_stream_returns_many() {
    let (_m, mut c) = start().await;

    // pack() concatenates, unpack() returns one value per object
    must_int!(c, "EVAL", "local a, b, c = cmsgpack.unpack(cmsgpack.pack(1, 2, 3)) return a + b + c", "0"; 6);
}

#[tokio::test]
async fn test_cmsgpack_decodes_foreign_bytes() {
    let (_m, mut c) = start().await;

    // Bytes as a real MessagePack encoder (msgpackr) emits them, not as pack()
    // does: fixarray(3) of "job", uint16 1000, nil -- the shape BullMQ puts in
    // ARGV[1] and reads back as args[1], args[2], args[3].
    must_str!(
        c,
        "EVAL",
        "local raw = string.char(0x93, 0xa3) .. 'job' .. string.char(0xcd, 0x03, 0xe8, 0xc0) \
         local t = cmsgpack.unpack(raw) \
         if t[1] ~= 'job' then return 'bad str' end \
         if t[2] ~= 1000 then return 'bad int' end \
         if t[3] ~= nil then return 'bad nil' end \
         return 'ok'",
        "0";
        "ok"
    );
}

#[tokio::test]
async fn test_cmsgpack_mixed_table_keeps_named_keys() {
    let (_m, mut c) = start().await;

    // A table with both numbered and named entries packs as a map, so the
    // named ones are still there afterwards.
    must_str!(
        c,
        "EVAL",
        "local t = cmsgpack.unpack(cmsgpack.pack({'a', 'b', foo = 'kept'})) \
         if t.foo ~= 'kept' then return 'lost named' end \
         if t[1] ~= 'a' or t[2] ~= 'b' then return 'lost numbered' end \
         return 'ok'",
        "0";
        "ok"
    );
}

/// Lua that renders a string as hex, for comparing packed bytes.
const HEX: &str = "local function hex(s) \
     return (s:gsub('.', function(c) return string.format('%02x', c:byte()) end)) end ";

#[tokio::test]
async fn test_cmsgpack_matches_redis_encoding() {
    let (_m, mut c) = start().await;

    // Byte for byte what Redis 8.12's cmsgpack emits for each.
    for (value, packed) in [
        ("3.5", "ca40600000"),
        ("0.1", "cb3fb999999999999a"),
        ("-0.0", "00"),
        ("2^63", "ca5f000000"),
        ("-33", "d0df"),
        ("65536", "ce00010000"),
        ("{}", "90"),
        ("{a = 1}", "81a16101"),
        (
            "{'a', 'b', foo = 'kept'}",
            "8301a16102a162a3666f6fa46b657074",
        ),
        ("function() end", "c0"),
        ("{f = function() end}", "81a166c0"),
    ] {
        let script = format!("{HEX} return hex(cmsgpack.pack({value}))");
        must_str!(c, "EVAL", &script, "0"; packed);
    }
}

#[tokio::test]
async fn test_cmsgpack_pack_nesting_limit() {
    let (_m, mut c) = start().await;

    // The table sixteen levels down packs as nil, so a table that contains
    // itself still packs.
    let sixteen = format!("{}c0", "91".repeat(16));
    let script = format!(
        "{HEX} local t = {{}} local cur = t for _ = 1, 20 do cur[1] = {{}} cur = cur[1] end \
         return hex(cmsgpack.pack(t))"
    );
    must_str!(c, "EVAL", &script, "0"; sixteen.as_str());
    let script = format!("{HEX} local t = {{}} t[1] = t return hex(cmsgpack.pack(t))");
    must_str!(c, "EVAL", &script, "0"; sixteen.as_str());
}

#[tokio::test]
async fn test_cmsgpack_packs_large_map() {
    let (_m, mut c) = start().await;

    must_int!(
        c,
        "EVAL",
        "local t = {} for i = 1, 65536 do t['k' .. i] = i end \
         return cmsgpack.unpack(cmsgpack.pack(t)).k65536",
        "0";
        65536
    );
}

#[tokio::test]
async fn test_cmsgpack_unpack_nesting_limit() {
    let (_m, mut c) = start().await;

    // Each level holds two of the 8000 stack slots a Lua C call may use, so
    // Redis decodes 3999 levels and refuses the next.
    must_str!(
        c,
        "EVAL",
        "local ok, err = pcall(cmsgpack.unpack, string.rep(string.char(0x91), 3999) .. string.char(0xc0)) \
         return tostring(ok)",
        "0";
        "true"
    );
    must_str!(
        c,
        "EVAL",
        "local ok, err = pcall(cmsgpack.unpack, string.rep(string.char(0x91), 4000) .. string.char(0xc0)) \
         return err",
        "0";
        "stack overflow (in function mp_decode_to_lua_array)"
    );
    must_str!(
        c,
        "EVAL",
        "local ok, err = pcall(cmsgpack.unpack, string.rep(string.char(1), 8000)) return err",
        "0";
        "stack overflow (too many return values at once; use unpack_one or unpack_limit instead.)"
    );
}

#[tokio::test]
async fn test_cmsgpack_unpack_errors_match_redis() {
    let (_m, mut c) = start().await;

    for (input, err) in [
        // bin is newer than lua-cmsgpack 0.4.0
        ("string.char(0xc4, 1, 0)", "Bad data format in input."),
        (
            "string.char(0xd6, 0xff, 0, 0, 0, 1)",
            "Bad data format in input.",
        ),
        ("string.char(0xcd, 0xff)", "Missing bytes in input."),
        ("string.char(0x81, 0xc0, 1)", "table index is nil"),
        ("nil", "bad argument #1 to '?' (string expected, got nil)"),
    ] {
        let script = format!("local ok, err = pcall(cmsgpack.unpack, {input}) return err");
        must_str!(c, "EVAL", &script, "0"; err);
    }
}

#[tokio::test]
async fn test_cmsgpack_unpack_uint64_wraps() {
    let (_m, mut c) = start().await;

    // Redis pushes a uint64 as a signed integer
    must_int!(
        c,
        "EVAL",
        "return cmsgpack.unpack(string.char(0xcf) .. string.rep(string.char(0xff), 8))",
        "0";
        -1
    );
}

#[tokio::test]
async fn test_cmsgpack_unpack_one_and_limit() {
    let (_m, mut c) = start().await;

    // The offset to continue from comes first, -1 once the input is used up
    must_str!(
        c,
        "EVAL",
        "local s = string.char(1, 2, 3) \
         local a = {cmsgpack.unpack_one(s)} \
         local b = {cmsgpack.unpack_one(s, 2)} \
         local l = {cmsgpack.unpack_limit(s, 2)} \
         return table.concat(a, ',') .. ' ' .. table.concat(b, ',') .. ' ' .. table.concat(l, ',')",
        "0";
        "1,1 -1,3 2,1,2"
    );
}

#[tokio::test]
async fn test_cmsgpack_argument_handling_matches_redis() {
    let (_m, mut c) = start().await;

    // unpack coerces a number to a string, as Lua and Redis do.
    must_str!(
        c,
        "EVAL",
        "local ok = pcall(function() return cmsgpack.unpack(5) end) return tostring(ok)",
        "0";
        "true"
    );
    // pack with nothing to pack is an error, as in Redis.
    must_str!(
        c,
        "EVAL",
        "local ok = pcall(function() return cmsgpack.pack() end) return tostring(ok)",
        "0";
        "false"
    );
}

#[tokio::test]
async fn test_sandbox_globals_match_redis() {
    let (_m, mut c) = start().await;

    // Redis leaves these out. io.popen runs shell commands, require, module
    // and package load code from disk, getfenv and setfenv get around the
    // globals guard, and newproxy makes userdata with a finalizer.
    for name in [
        "newproxy", "io", "require", "module", "package", "getfenv", "setfenv", "print",
        "loadfile", "dofile", "debug",
    ] {
        must_fail!(
            c, "EVAL", format!("return {name}"), "0";
            format!("nonexistent global variable '{name}'").as_str()
        );
        // rawget skips the guard, so this checks the value is gone.
        must_str!(c, "EVAL", format!("return type(rawget(_G, '{name}'))"), "0"; "nil");
    }
    must_strs!(
        c, "EVAL", "local out = {} for k in pairs(os) do out[#out+1] = k end return out", "0";
        ["clock"]
    );
}

#[tokio::test]
async fn test_the_clock_stands_still_while_a_script_runs() {
    let (_m, mut c) = start().await;

    // os.clock is CPU time, which a busy loop spends as fast as wall time.
    must_str!(
        c,
        "EVAL",
        "redis.call('SET', 'k', 'v', 'PX', '20') \
         local s = os.clock() while os.clock() - s < 0.1 do end \
         return redis.call('GET', 'k') .. ':' .. redis.call('PTTL', 'k')",
        "0";
        "v:20"
    );
    must_nil!(c, "GET", "k");
}
