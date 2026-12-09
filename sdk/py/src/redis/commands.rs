// Each entry declares a typed native method; execution and tracing are shared.
commands! {
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[int]")]
    fn generic_exists(keys: Vec<String>) => Reply::Int; {
        add_keys(core::Command::new("exists", "EXISTS", false), keys)?
    }
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[int]")]
    fn generic_delete(keys: Vec<String>) => Reply::Int; {
        add_keys(core::Command::new("del", "DEL", true), keys)?
    }
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[int]")]
    fn generic_unlink(keys: Vec<String>) => Reply::Int; {
        add_keys(core::Command::new("unlink", "UNLINK", true), keys)?
    }
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[int]")]
    fn generic_touch(keys: Vec<String>) => Reply::Int; {
        add_keys(core::Command::new("touch", "TOUCH", false), keys)?
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn generic_ttl(key: String) => Reply::Int; {
        core::Command::new("ttl", "TTL", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn generic_pttl(key: String) => Reply::Int; {
        core::Command::new("pttl", "PTTL", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn generic_expiretime(key: String) => Reply::Int; {
        core::Command::new("expiretime", "EXPIRETIME", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn generic_pexpiretime(key: String) => Reply::Int; {
        core::Command::new("pexpiretime", "PEXPIRETIME", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[str]")]
    fn generic_type(key: String) => Reply::Text; {
        core::Command::new("type", "TYPE", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[bool]")]
    fn generic_persist(key: String) => Reply::Bool; {
        core::Command::new("persist", "PERSIST", true).key(key.into_bytes())
    }
    #[pyo3(signature = (key, seconds, *, condition=None, source=None) -> "typing.Awaitable[bool]")]
    fn generic_expire(key: String, seconds: i64 , condition: Option<String>) => Reply::Bool; {
        let cmd = core::Command::new("expire", "EXPIRE", true).key(key.into_bytes()).arg(seconds.to_string());
        match condition { Some(c) => cmd.arg(choice(&c, &["NX", "XX", "GT", "LT"])?), None => cmd }
    }
    #[pyo3(signature = (key, milliseconds, *, condition=None, source=None) -> "typing.Awaitable[bool]")]
    fn generic_pexpire(key: String, milliseconds: i64 , condition: Option<String>) => Reply::Bool; {
        let cmd = core::Command::new("pexpire", "PEXPIRE", true).key(key.into_bytes()).arg(milliseconds.to_string());
        match condition { Some(c) => cmd.arg(choice(&c, &["NX", "XX", "GT", "LT"])?), None => cmd }
    }
    #[pyo3(signature = (key, timestamp, *, condition=None, source=None) -> "typing.Awaitable[bool]")]
    fn generic_expireat(key: String, timestamp: i64 , condition: Option<String>) => Reply::Bool; {
        let cmd = core::Command::new("expireat", "EXPIREAT", true).key(key.into_bytes()).arg(timestamp.to_string());
        match condition { Some(c) => cmd.arg(choice(&c, &["NX", "XX", "GT", "LT"])?), None => cmd }
    }
    #[pyo3(signature = (key, timestamp, *, condition=None, source=None) -> "typing.Awaitable[bool]")]
    fn generic_pexpireat(key: String, timestamp: i64 , condition: Option<String>) => Reply::Bool; {
        let cmd = core::Command::new("pexpireat", "PEXPIREAT", true).key(key.into_bytes()).arg(timestamp.to_string());
        match condition { Some(c) => cmd.arg(choice(&c, &["NX", "XX", "GT", "LT"])?), None => cmd }
    }
    #[pyo3(signature = (key, destination, *, source=None) -> "typing.Awaitable[None]")]
    fn generic_rename(key: String, destination: String) => Reply::None; {
        core::Command::new("rename", "RENAME", true).key(key.into_bytes()).key(destination.into_bytes())
    }
    #[pyo3(signature = (key, destination, *, source=None) -> "typing.Awaitable[bool]")]
    fn generic_renamenx(key: String, destination: String) => Reply::Bool; {
        core::Command::new("renamenx", "RENAMENX", true).key(key.into_bytes()).key(destination.into_bytes())
    }
    #[pyo3(signature = (key, destination, *, replace=false, source=None) -> "typing.Awaitable[bool]")]
    fn generic_copy(key: String, destination: String , replace: bool) => Reply::Bool; {
        let cmd = core::Command::new("copy", "COPY", true).key(key.into_bytes()).key(destination.into_bytes());
        if replace { cmd.arg("REPLACE") } else { cmd }
    }
    #[pyo3(signature = (cursor, *, pattern=None, count=None, key_type=None, source=None) -> "typing.Awaitable[tuple[int, list[bytes]]]")]
    fn generic_scan(cursor: u64 , pattern: Option<String>, count: Option<u64>, key_type: Option<String>) => Reply::Scan; {
        // The pattern follows the database's prefix, its glob characters
        // escaped, so that it matches only this database's keys.
        let cmd = core::Command::new("scan", "SCAN", false).arg(cursor.to_string()).arg("MATCH").pattern(pattern.unwrap_or_else(|| "*".into()).into_bytes());
        option(option(cmd, "COUNT", count), "TYPE", key_type)
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn string_get(key: String) => Reply::OptionalBytes; {
        core::Command::new("get", "GET", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn string_strlen(key: String) => Reply::Int; {
        core::Command::new("strlen", "STRLEN", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn string_getdel(key: String) => Reply::OptionalBytes; {
        core::Command::new("getdel", "GETDEL", true).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn string_incr(key: String) => Reply::Int; {
        core::Command::new("incr", "INCR", true).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn string_decr(key: String) => Reply::Int; {
        core::Command::new("decr", "DECR", true).key(key.into_bytes())
    }
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[list[typing.Optional[bytes]]]")]
    fn string_mget(keys: Vec<String>) => Reply::OptionalBytesList; {
        add_keys(core::Command::new("mget", "MGET", false), keys)?
    }
    #[pyo3(signature = (key, start, end, *, source=None) -> "typing.Awaitable[bytes]")]
    fn string_getrange(key: String, start: i64, end: i64) => Reply::Bytes; {
        core::Command::new("getrange", "GETRANGE", false).key(key.into_bytes()).arg(start.to_string()).arg(end.to_string())
    }
    #[pyo3(signature = (key, value, *, ex=None, px=None, exat=None, pxat=None, keepttl=false, nx=false, xx=false, get=false, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn string_set(key: String, value: Bound<'py, PyBytes> , ex: Option<u64>, px: Option<u64>, exat: Option<u64>, pxat: Option<u64>, keepttl: bool, nx: bool, xx: bool, get: bool) => if get { Reply::OptionalBytes } else if nx || xx { Reply::Raw } else { Reply::None }; {
        if nx && xx { return Err(PyValueError::new_err("nx and xx are mutually exclusive")); }
        let expiries = [ex.is_some(), px.is_some(), exat.is_some(), pxat.is_some(), keepttl];
        if expiries.iter().filter(|v| **v).count() > 1 { return Err(PyValueError::new_err("expiry options are mutually exclusive")); }
        let mut cmd = core::Command::new("set", "SET", true).key(key.into_bytes()).arg(value.as_bytes());
        cmd = option(option(option(option(cmd, "EX", ex), "PX", px), "EXAT", exat), "PXAT", pxat);
        if keepttl { cmd = cmd.arg("KEEPTTL"); }
        if nx { cmd = cmd.arg("NX"); }
        if xx { cmd = cmd.arg("XX"); }
        if get { cmd = cmd.arg("GET"); }
        cmd
    }
    #[pyo3(signature = (key, seconds, value, *, source=None) -> "typing.Awaitable[None]")]
    fn string_setex(key: String, seconds: u64, value: Bound<'py, PyBytes>) => Reply::None; {
        core::Command::new("setex", "SETEX", true).key(key.into_bytes()).arg(seconds.to_string()).arg(value.as_bytes())
    }
    #[pyo3(signature = (key, milliseconds, value, *, source=None) -> "typing.Awaitable[None]")]
    fn string_psetex(key: String, milliseconds: u64, value: Bound<'py, PyBytes>) => Reply::None; {
        core::Command::new("psetex", "PSETEX", true).key(key.into_bytes()).arg(milliseconds.to_string()).arg(value.as_bytes())
    }
    #[pyo3(signature = (key, value, *, source=None) -> "typing.Awaitable[bool]")]
    fn string_setnx(key: String, value: Bound<'py, PyBytes>) => Reply::Bool; {
        core::Command::new("setnx", "SETNX", true).key(key.into_bytes()).arg(value.as_bytes())
    }
    #[pyo3(signature = (key, value, *, source=None) -> "typing.Awaitable[int]")]
    fn string_append(key: String, value: Bound<'py, PyBytes>) => Reply::Int; {
        core::Command::new("append", "APPEND", true).key(key.into_bytes()).arg(value.as_bytes())
    }
    #[pyo3(signature = (items, *, source=None) -> "typing.Awaitable[None]")]
    fn string_mset(items: Vec<(String, Bound<'py, PyBytes>)>) => Reply::None; {
        if items.is_empty() { return Err(PyValueError::new_err("items must not be empty")); }
        let mut cmd = core::Command::new("mset", "MSET", true);
        for (key, value) in items { cmd = cmd.key(key.into_bytes()).arg(value.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (items, *, source=None) -> "typing.Awaitable[bool]")]
    fn string_msetnx(items: Vec<(String, Bound<'py, PyBytes>)>) => Reply::Bool; {
        if items.is_empty() { return Err(PyValueError::new_err("items must not be empty")); }
        let mut cmd = core::Command::new("msetnx", "MSETNX", true);
        for (key, value) in items { cmd = cmd.key(key.into_bytes()).arg(value.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, *, ex=None, px=None, exat=None, pxat=None, persist=false, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn string_getex(key: String , ex: Option<u64>, px: Option<u64>, exat: Option<u64>, pxat: Option<u64>, persist: bool) => Reply::OptionalBytes; {
        if [ex.is_some(), px.is_some(), exat.is_some(), pxat.is_some(), persist].iter().filter(|v| **v).count() > 1 { return Err(PyValueError::new_err("expiry options are mutually exclusive")); }
        let cmd = core::Command::new("getex", "GETEX", true).key(key.into_bytes());
        let cmd = option(option(option(option(cmd, "EX", ex), "PX", px), "EXAT", exat), "PXAT", pxat);
        if persist { cmd.arg("PERSIST") } else { cmd }
    }
    #[pyo3(signature = (key, offset, value, *, source=None) -> "typing.Awaitable[int]")]
    fn string_setrange(key: String, offset: u64, value: Bound<'py, PyBytes>) => Reply::Int; {
        core::Command::new("setrange", "SETRANGE", true).key(key.into_bytes()).arg(offset.to_string()).arg(value.as_bytes())
    }
    #[pyo3(signature = (key, amount, *, source=None) -> "typing.Awaitable[int]")]
    fn string_incrby(key: String, amount: i64) => Reply::Int; {
        core::Command::new("incrby", "INCRBY", true).key(key.into_bytes()).arg(amount.to_string())
    }
    #[pyo3(signature = (key, amount, *, source=None) -> "typing.Awaitable[float]")]
    fn string_incrbyfloat(key: String, amount: f64) => Reply::Float; {
        core::Command::new("incrbyfloat", "INCRBYFLOAT", true).key(key.into_bytes()).arg(amount.to_string())
    }
    #[pyo3(signature = (key, amount, *, source=None) -> "typing.Awaitable[int]")]
    fn string_decrby(key: String, amount: i64) => Reply::Int; {
        core::Command::new("decrby", "DECRBY", true).key(key.into_bytes()).arg(amount.to_string())
    }
    #[pyo3(signature = (key, offset, *, source=None) -> "typing.Awaitable[int]")]
    fn bitmap_getbit(key: String, offset: u64) => Reply::Int; {
        core::Command::new("getbit", "GETBIT", false).key(key.into_bytes()).arg(offset.to_string())
    }
    #[pyo3(signature = (key, offset, value, *, source=None) -> "typing.Awaitable[int]")]
    fn bitmap_setbit(key: String, offset: u64, value: bool) => Reply::Int; {
        core::Command::new("setbit", "SETBIT", true).key(key.into_bytes()).arg(offset.to_string()).arg(if value { "1" } else { "0" })
    }
    #[pyo3(signature = (key, *, start=None, end=None, unit=None, source=None) -> "typing.Awaitable[int]")]
    fn bitmap_bitcount(key: String , start: Option<i64>, end: Option<i64>, unit: Option<String>) => Reply::Int; {
        let mut cmd = core::Command::new("bitcount", "BITCOUNT", false).key(key.into_bytes());
        if end.is_some() && start.is_none() { return Err(PyValueError::new_err("end requires start")); }
        if start.is_some() != end.is_some() { return Err(PyValueError::new_err("start and end must be supplied together")); }
        if unit.is_some() && end.is_none() { return Err(PyValueError::new_err("unit requires start and end")); }
        if let Some(v) = start { cmd = cmd.arg(v.to_string()); }
        if let Some(v) = end { cmd = cmd.arg(v.to_string()); }
        if let Some(v) = unit { cmd = cmd.arg(choice(&v, &["BYTE", "BIT"])?); }
        cmd
    }
    #[pyo3(signature = (key, bit, *, start=None, end=None, unit=None, source=None) -> "typing.Awaitable[int]")]
    fn bitmap_bitpos(key: String, bit: bool , start: Option<i64>, end: Option<i64>, unit: Option<String>) => Reply::Int; {
        let mut cmd = core::Command::new("bitpos", "BITPOS", false).key(key.into_bytes()).arg(if bit { "1" } else { "0" });
        if end.is_some() && start.is_none() { return Err(PyValueError::new_err("end requires start")); }
        if unit.is_some() && end.is_none() { return Err(PyValueError::new_err("unit requires start and end")); }
        if let Some(v) = start { cmd = cmd.arg(v.to_string()); }
        if let Some(v) = end { cmd = cmd.arg(v.to_string()); }
        if let Some(v) = unit { cmd = cmd.arg(choice(&v, &["BYTE", "BIT"])?); }
        cmd
    }
    #[pyo3(signature = (operation, destination, keys, *, source=None) -> "typing.Awaitable[int]")]
    fn bitmap_bitop(operation: String, destination: String, keys: Vec<String>) => Reply::Int; {
        let operation = choice(&operation, &["AND", "OR", "XOR", "NOT"])?;
        if operation == "NOT" && keys.len() != 1 { return Err(PyValueError::new_err("NOT requires exactly one source key")); }
        add_keys(core::Command::new("bitop", "BITOP", true).arg(operation).key(destination.into_bytes()), keys)?
    }
    #[pyo3(signature = (key, field, *, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn hash_hget(key: String, field: String) => Reply::OptionalBytes; {
        core::Command::new("hget", "HGET", false).key(key.into_bytes()).arg(field.into_bytes())
    }
    #[pyo3(signature = (key, field, *, source=None) -> "typing.Awaitable[bool]")]
    fn hash_hexists(key: String, field: String) => Reply::Bool; {
        core::Command::new("hexists", "HEXISTS", false).key(key.into_bytes()).arg(field.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[dict[bytes, bytes]]")]
    fn hash_hgetall(key: String) => Reply::Hash; {
        core::Command::new("hgetall", "HGETALL", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn hash_hlen(key: String) => Reply::Int; {
        core::Command::new("hlen", "HLEN", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[list[bytes]]")]
    fn hash_hkeys(key: String) => Reply::BytesList; {
        core::Command::new("hkeys", "HKEYS", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[list[bytes]]")]
    fn hash_hvals(key: String) => Reply::BytesList; {
        core::Command::new("hvals", "HVALS", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, fields, *, source=None) -> "typing.Awaitable[list[typing.Optional[bytes]]]")]
    fn hash_hmget(key: String, fields: Vec<String>) => Reply::OptionalBytesList; {
        strings(core::Command::new("hmget", "HMGET", false).key(key.into_bytes()), fields)?
    }
    #[pyo3(signature = (key, fields, *, source=None) -> "typing.Awaitable[int]")]
    fn hash_hdel(key: String, fields: Vec<String>) => Reply::Int; {
        strings(core::Command::new("hdel", "HDEL", true).key(key.into_bytes()), fields)?
    }
    #[pyo3(signature = (key, items, *, source=None) -> "typing.Awaitable[int]")]
    fn hash_hset(key: String, items: Vec<(String, Bound<'py, PyBytes>)>) => Reply::Int; {
        if items.is_empty() { return Err(PyValueError::new_err("items must not be empty")); }
        let mut cmd = core::Command::new("hset", "HSET", true).key(key.into_bytes());
        for (field, value) in items { cmd = cmd.arg(field.into_bytes()).arg(value.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, field, value, *, source=None) -> "typing.Awaitable[bool]")]
    fn hash_hsetnx(key: String, field: String, value: Bound<'py, PyBytes>) => Reply::Bool; {
        core::Command::new("hsetnx", "HSETNX", true).key(key.into_bytes()).arg(field.into_bytes()).arg(value.as_bytes())
    }
    #[pyo3(signature = (key, field, amount, *, source=None) -> "typing.Awaitable[int]")]
    fn hash_hincrby(key: String, field: String, amount: i64) => Reply::Int; {
        core::Command::new("hincrby", "HINCRBY", true).key(key.into_bytes()).arg(field.into_bytes()).arg(amount.to_string())
    }
    #[pyo3(signature = (key, field, amount, *, source=None) -> "typing.Awaitable[float]")]
    fn hash_hincrbyfloat(key: String, field: String, amount: f64) => Reply::Float; {
        core::Command::new("hincrbyfloat", "HINCRBYFLOAT", true).key(key.into_bytes()).arg(field.into_bytes()).arg(amount.to_string())
    }
    #[pyo3(signature = (key, *, count=None, withvalues=false, source=None) -> "typing.Awaitable[typing.Any]")]
    fn hash_hrandfield(key: String , count: Option<i64>, withvalues: bool) => if withvalues { Reply::Raw } else { count_reply(count) }; {
        if withvalues && count.is_none() { return Err(PyValueError::new_err("withvalues requires count")); }
        let mut cmd = core::Command::new("hrandfield", "HRANDFIELD", false).key(key.into_bytes());
        if let Some(v) = count { cmd = cmd.arg(v.to_string()); }
        if withvalues { cmd = cmd.arg("WITHVALUES"); }
        cmd
    }
    #[pyo3(signature = (key, cursor, *, pattern=None, count=None, source=None) -> "typing.Awaitable[tuple[int, dict[bytes, bytes]]]")]
    fn hash_hscan(key: String, cursor: u64 , pattern: Option<String>, count: Option<u64>) => Reply::HashScan; {
        scan(core::Command::new("hscan", "HSCAN", false).key(key.into_bytes()).arg(cursor.to_string()), pattern, count)
    }
    #[pyo3(signature = (key, cursor, *, pattern=None, count=None, source=None) -> "typing.Awaitable[tuple[int, list[bytes]]]")]
    fn set_sscan(key: String, cursor: u64 , pattern: Option<String>, count: Option<u64>) => Reply::MemberScan; {
        scan(core::Command::new("sscan", "SSCAN", false).key(key.into_bytes()).arg(cursor.to_string()), pattern, count)
    }
    #[pyo3(signature = (key, cursor, *, pattern=None, count=None, source=None) -> "typing.Awaitable[tuple[int, list[tuple[bytes, float]]]]")]
    fn sorted_set_zscan(key: String, cursor: u64 , pattern: Option<String>, count: Option<u64>) => Reply::SortedScan; {
        scan(core::Command::new("zscan", "ZSCAN", false).key(key.into_bytes()).arg(cursor.to_string()), pattern, count)
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn list_llen(key: String) => Reply::Int; {
        core::Command::new("llen", "LLEN", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, index, *, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn list_lindex(key: String, index: i64) => Reply::OptionalBytes; {
        core::Command::new("lindex", "LINDEX", false).key(key.into_bytes()).arg(index.to_string())
    }
    #[pyo3(signature = (key, start, stop, *, source=None) -> "typing.Awaitable[list[bytes]]")]
    fn list_lrange(key: String, start: i64, stop: i64) => Reply::BytesList; {
        core::Command::new("lrange", "LRANGE", false).key(key.into_bytes()).arg(start.to_string()).arg(stop.to_string())
    }
    #[pyo3(signature = (key, start, stop, *, source=None) -> "typing.Awaitable[None]")]
    fn list_ltrim(key: String, start: i64, stop: i64) => Reply::None; {
        core::Command::new("ltrim", "LTRIM", true).key(key.into_bytes()).arg(start.to_string()).arg(stop.to_string())
    }
    #[pyo3(signature = (key, element, *, rank=None, count=None, maxlen=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn list_lpos(key: String, element: Bound<'py, PyBytes> , rank: Option<i64>, count: Option<u64>, maxlen: Option<u64>) => if count.is_some() { Reply::Raw } else { Reply::OptionalInt }; {
        let cmd = core::Command::new("lpos", "LPOS", false).key(key.into_bytes()).arg(element.as_bytes());
        option(option(option(cmd, "RANK", rank), "COUNT", count), "MAXLEN", maxlen)
    }
    #[pyo3(signature = (key, values, *, source=None) -> "typing.Awaitable[int]")]
    fn list_lpush(key: String, values: Vec<Bound<'py, PyBytes>>) => Reply::Int; {
        blobs(core::Command::new("lpush", "LPUSH", true).key(key.into_bytes()), values)?
    }
    #[pyo3(signature = (key, values, *, source=None) -> "typing.Awaitable[int]")]
    fn list_rpush(key: String, values: Vec<Bound<'py, PyBytes>>) => Reply::Int; {
        blobs(core::Command::new("rpush", "RPUSH", true).key(key.into_bytes()), values)?
    }
    #[pyo3(signature = (key, values, *, source=None) -> "typing.Awaitable[int]")]
    fn list_lpushx(key: String, values: Vec<Bound<'py, PyBytes>>) => Reply::Int; {
        blobs(core::Command::new("lpushx", "LPUSHX", true).key(key.into_bytes()), values)?
    }
    #[pyo3(signature = (key, values, *, source=None) -> "typing.Awaitable[int]")]
    fn list_rpushx(key: String, values: Vec<Bound<'py, PyBytes>>) => Reply::Int; {
        blobs(core::Command::new("rpushx", "RPUSHX", true).key(key.into_bytes()), values)?
    }
    #[pyo3(signature = (key, *, count=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn list_lpop(key: String , count: Option<u64>) => if count.is_some() { Reply::Raw } else { Reply::OptionalBytes }; {
        let cmd = core::Command::new("lpop", "LPOP", true).key(key.into_bytes());
        match count { Some(v) => cmd.arg(v.to_string()), None => cmd }
    }
    #[pyo3(signature = (key, *, count=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn list_rpop(key: String , count: Option<u64>) => if count.is_some() { Reply::Raw } else { Reply::OptionalBytes }; {
        let cmd = core::Command::new("rpop", "RPOP", true).key(key.into_bytes());
        match count { Some(v) => cmd.arg(v.to_string()), None => cmd }
    }
    #[pyo3(signature = (key, index, value, *, source=None) -> "typing.Awaitable[None]")]
    fn list_lset(key: String, index: i64, value: Bound<'py, PyBytes>) => Reply::None; {
        core::Command::new("lset", "LSET", true).key(key.into_bytes()).arg(index.to_string()).arg(value.as_bytes())
    }
    #[pyo3(signature = (key, position, pivot, value, *, source=None) -> "typing.Awaitable[int]")]
    fn list_linsert(key: String, position: String, pivot: Bound<'py, PyBytes>, value: Bound<'py, PyBytes>) => Reply::Int; {
        core::Command::new("linsert", "LINSERT", true).key(key.into_bytes()).arg(choice(&position, &["BEFORE", "AFTER"])?).arg(pivot.as_bytes()).arg(value.as_bytes())
    }
    #[pyo3(signature = (key, count, value, *, source=None) -> "typing.Awaitable[int]")]
    fn list_lrem(key: String, count: i64, value: Bound<'py, PyBytes>) => Reply::Int; {
        core::Command::new("lrem", "LREM", true).key(key.into_bytes()).arg(count.to_string()).arg(value.as_bytes())
    }
    #[pyo3(signature = (key, destination, from_side, to_side, *, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn list_lmove(key: String, destination: String, from_side: String, to_side: String) => Reply::OptionalBytes; {
        core::Command::new("lmove", "LMOVE", true).key(key.into_bytes()).key(destination.into_bytes()).arg(choice(&from_side, &["LEFT", "RIGHT"])?).arg(choice(&to_side, &["LEFT", "RIGHT"])?)
    }
    #[pyo3(signature = (keys, timeout, *, source=None) -> "typing.Awaitable[typing.Optional[tuple[str, bytes]]]")]
    fn list_blpop(keys: Vec<String>, timeout: f64) => Reply::Popped, blocking = true; {
        add_keys(core::Command::new("blpop", "BLPOP", true), keys)?.arg(timeout_arg(timeout)?)
    }
    #[pyo3(signature = (keys, timeout, *, source=None) -> "typing.Awaitable[typing.Optional[tuple[str, bytes]]]")]
    fn list_brpop(keys: Vec<String>, timeout: f64) => Reply::Popped, blocking = true; {
        add_keys(core::Command::new("brpop", "BRPOP", true), keys)?.arg(timeout_arg(timeout)?)
    }
    #[pyo3(signature = (key, destination, from_side, to_side, timeout, *, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn list_blmove(key: String, destination: String, from_side: String, to_side: String, timeout: f64) => Reply::OptionalBytes, blocking = true; {
        core::Command::new("blmove", "BLMOVE", true).key(key.into_bytes()).key(destination.into_bytes()).arg(choice(&from_side, &["LEFT", "RIGHT"])?).arg(choice(&to_side, &["LEFT", "RIGHT"])?).arg(timeout_arg(timeout)?)
    }
    #[pyo3(signature = (keys, direction, count, timeout, *, source=None) -> "typing.Awaitable[typing.Optional[tuple[str, list[bytes]]]]")]
    fn list_blmpop(keys: Vec<String>, direction: String, count: u64, timeout: f64) => Reply::PoppedMany, blocking = true; {
        let n = keys.len();
        let cmd = core::Command::new("blmpop", "BLMPOP", true).arg(timeout_arg(timeout)?).arg(n.to_string());
        add_keys(cmd, keys)?.arg(choice(&direction, &["LEFT", "RIGHT"])?).arg("COUNT").arg(count.to_string())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[list[bytes]]")]
    fn set_smembers(key: String) => Reply::BytesList; {
        core::Command::new("smembers", "SMEMBERS", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn set_scard(key: String) => Reply::Int; {
        core::Command::new("scard", "SCARD", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, member, *, source=None) -> "typing.Awaitable[bool]")]
    fn set_sismember(key: String, member: Bound<'py, PyBytes>) => Reply::Bool; {
        core::Command::new("sismember", "SISMEMBER", false).key(key.into_bytes()).arg(member.as_bytes())
    }
    #[pyo3(signature = (key, members, *, source=None) -> "typing.Awaitable[list[bool]]")]
    fn set_smismember(key: String, members: Vec<Bound<'py, PyBytes>>) => Reply::Bools; {
        blobs(core::Command::new("smismember", "SMISMEMBER", false).key(key.into_bytes()), members)?
    }
    #[pyo3(signature = (key, members, *, source=None) -> "typing.Awaitable[int]")]
    fn set_sadd(key: String, members: Vec<Bound<'py, PyBytes>>) => Reply::Int; {
        blobs(core::Command::new("sadd", "SADD", true).key(key.into_bytes()), members)?
    }
    #[pyo3(signature = (key, members, *, source=None) -> "typing.Awaitable[int]")]
    fn set_srem(key: String, members: Vec<Bound<'py, PyBytes>>) => Reply::Int; {
        blobs(core::Command::new("srem", "SREM", true).key(key.into_bytes()), members)?
    }
    #[pyo3(signature = (key, *, count=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn set_srandmember(key: String , count: Option<i64>) => count_reply(count); {
        let cmd = core::Command::new("srandmember", "SRANDMEMBER", false).key(key.into_bytes());
        match count { Some(v) => cmd.arg(v.to_string()), None => cmd }
    }
    #[pyo3(signature = (key, *, count=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn set_spop(key: String , count: Option<i64>) => count_reply(count); {
        let cmd = core::Command::new("spop", "SPOP", true).key(key.into_bytes());
        match count { Some(v) => cmd.arg(v.to_string()), None => cmd }
    }
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[list[bytes]]")]
    fn set_sdiff(keys: Vec<String>) => Reply::BytesList; {
        add_keys(core::Command::new("sdiff", "SDIFF", false), keys)?
    }
    #[pyo3(signature = (destination, keys, *, source=None) -> "typing.Awaitable[int]")]
    fn set_sdiffstore(destination: String, keys: Vec<String>) => Reply::Int; {
        add_keys(core::Command::new("sdiffstore", "SDIFFSTORE", true).key(destination.into_bytes()), keys)?
    }
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[list[bytes]]")]
    fn set_sinter(keys: Vec<String>) => Reply::BytesList; {
        add_keys(core::Command::new("sinter", "SINTER", false), keys)?
    }
    #[pyo3(signature = (destination, keys, *, source=None) -> "typing.Awaitable[int]")]
    fn set_sinterstore(destination: String, keys: Vec<String>) => Reply::Int; {
        add_keys(core::Command::new("sinterstore", "SINTERSTORE", true).key(destination.into_bytes()), keys)?
    }
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[list[bytes]]")]
    fn set_sunion(keys: Vec<String>) => Reply::BytesList; {
        add_keys(core::Command::new("sunion", "SUNION", false), keys)?
    }
    #[pyo3(signature = (destination, keys, *, source=None) -> "typing.Awaitable[int]")]
    fn set_sunionstore(destination: String, keys: Vec<String>) => Reply::Int; {
        add_keys(core::Command::new("sunionstore", "SUNIONSTORE", true).key(destination.into_bytes()), keys)?
    }
    #[pyo3(signature = (key, destination, member, *, source=None) -> "typing.Awaitable[bool]")]
    fn set_smove(key: String, destination: String, member: Bound<'py, PyBytes>) => Reply::Bool; {
        core::Command::new("smove", "SMOVE", true).key(key.into_bytes()).key(destination.into_bytes()).arg(member.as_bytes())
    }
    #[pyo3(signature = (key, start, stop, *, withscores=false, source=None) -> "typing.Awaitable[typing.Any]")]
    fn sorted_set_zrange(key: String, start: i64, stop: i64 , withscores: bool) => if withscores { Reply::Scored } else { Reply::BytesList }; {
        let mut cmd = core::Command::new("zrange", "ZRANGE", false).key(key.into_bytes()).arg(start.to_string()).arg(stop.to_string());
        if withscores { cmd = cmd.arg("WITHSCORES"); }
        cmd
    }
    #[pyo3(signature = (key, start, stop, *, withscores=false, source=None) -> "typing.Awaitable[typing.Any]")]
    fn sorted_set_zrevrange(key: String, start: i64, stop: i64 , withscores: bool) => if withscores { Reply::Scored } else { Reply::BytesList }; {
        let mut cmd = core::Command::new("zrevrange", "ZREVRANGE", false).key(key.into_bytes()).arg(start.to_string()).arg(stop.to_string());
        if withscores { cmd = cmd.arg("WITHSCORES"); }
        cmd
    }
    #[pyo3(signature = (key, minimum, maximum, *, withscores=false, offset=None, count=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn sorted_set_zrangebyscore(key: String, minimum: String, maximum: String , withscores: bool, offset: Option<u64>, count: Option<u64>) => if withscores { Reply::Scored } else { Reply::BytesList }; {
        let mut cmd = core::Command::new("zrangebyscore", "ZRANGEBYSCORE", false).key(key.into_bytes()).arg(minimum.into_bytes()).arg(maximum.into_bytes());
        if withscores { cmd = cmd.arg("WITHSCORES"); }
        if offset.is_some() != count.is_some() { return Err(PyValueError::new_err("offset and count must be supplied together")); }
        if let (Some(offset), Some(count)) = (offset, count) { cmd = cmd.arg("LIMIT").arg(offset.to_string()).arg(count.to_string()); }
        cmd
    }
    #[pyo3(signature = (key, member, *, source=None) -> "typing.Awaitable[typing.Optional[float]]")]
    fn sorted_set_zscore(key: String, member: Bound<'py, PyBytes>) => Reply::OptionalFloat; {
        core::Command::new("zscore", "ZSCORE", false).key(key.into_bytes()).arg(member.as_bytes())
    }
    #[pyo3(signature = (key, member, *, source=None) -> "typing.Awaitable[typing.Optional[int]]")]
    fn sorted_set_zrank(key: String, member: Bound<'py, PyBytes>) => Reply::OptionalInt; {
        core::Command::new("zrank", "ZRANK", false).key(key.into_bytes()).arg(member.as_bytes())
    }
    #[pyo3(signature = (key, member, *, source=None) -> "typing.Awaitable[typing.Optional[int]]")]
    fn sorted_set_zrevrank(key: String, member: Bound<'py, PyBytes>) => Reply::OptionalInt; {
        core::Command::new("zrevrank", "ZREVRANK", false).key(key.into_bytes()).arg(member.as_bytes())
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn sorted_set_zcard(key: String) => Reply::Int; {
        core::Command::new("zcard", "ZCARD", false).key(key.into_bytes())
    }
    #[pyo3(signature = (key, minimum, maximum, *, source=None) -> "typing.Awaitable[int]")]
    fn sorted_set_zcount(key: String, minimum: String, maximum: String) => Reply::Int; {
        core::Command::new("zcount", "ZCOUNT", false).key(key.into_bytes()).arg(minimum.into_bytes()).arg(maximum.into_bytes())
    }
    #[pyo3(signature = (key, minimum, maximum, *, source=None) -> "typing.Awaitable[int]")]
    fn sorted_set_zremrangebyscore(key: String, minimum: String, maximum: String) => Reply::Int; {
        core::Command::new("zremrangebyscore", "ZREMRANGEBYSCORE", true).key(key.into_bytes()).arg(minimum.into_bytes()).arg(maximum.into_bytes())
    }
    #[pyo3(signature = (key, *, count=None, withscores=false, source=None) -> "typing.Awaitable[typing.Any]")]
    fn sorted_set_zrandmember(key: String , count: Option<i64>, withscores: bool) => if withscores { Reply::Scored } else { count_reply(count) }; {
        if withscores && count.is_none() { return Err(PyValueError::new_err("withscores requires count")); }
        let mut cmd = core::Command::new("zrandmember", "ZRANDMEMBER", false).key(key.into_bytes());
        if let Some(v) = count { cmd = cmd.arg(v.to_string()); }
        if withscores { cmd = cmd.arg("WITHSCORES"); }
        cmd
    }
    #[pyo3(signature = (key, items, *, nx=false, xx=false, gt=false, lt=false, ch=false, source=None) -> "typing.Awaitable[int]")]
    fn sorted_set_zadd(key: String, items: Vec<(f64, Bound<'py, PyBytes>)> , nx: bool, xx: bool, gt: bool, lt: bool, ch: bool) => Reply::Int; {
        if items.is_empty() { return Err(PyValueError::new_err("items must not be empty")); }
        if (nx && xx) || (gt && lt) || (nx && (gt || lt)) { return Err(PyValueError::new_err("incompatible ZADD options")); }
        let mut cmd = core::Command::new("zadd", "ZADD", true).key(key.into_bytes());
        if nx { cmd = cmd.arg("NX"); }
        if xx { cmd = cmd.arg("XX"); }
        if gt { cmd = cmd.arg("GT"); }
        if lt { cmd = cmd.arg("LT"); }
        if ch { cmd = cmd.arg("CH"); }
        for (score, member) in items { cmd = cmd.arg(score.to_string()).arg(member.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, members, *, source=None) -> "typing.Awaitable[int]")]
    fn sorted_set_zrem(key: String, members: Vec<Bound<'py, PyBytes>>) => Reply::Int; {
        blobs(core::Command::new("zrem", "ZREM", true).key(key.into_bytes()), members)?
    }
    #[pyo3(signature = (key, amount, member, *, source=None) -> "typing.Awaitable[float]")]
    fn sorted_set_zincrby(key: String, amount: f64, member: Bound<'py, PyBytes>) => Reply::Float; {
        core::Command::new("zincrby", "ZINCRBY", true).key(key.into_bytes()).arg(amount.to_string()).arg(member.as_bytes())
    }
    #[pyo3(signature = (key, *, count=1, source=None) -> "typing.Awaitable[list[tuple[bytes, float]]]")]
    fn sorted_set_zpopmin(key: String , count: u64) => Reply::Scored; {
        core::Command::new("zpopmin", "ZPOPMIN", true).key(key.into_bytes()).arg(count.to_string())
    }
    #[pyo3(signature = (key, *, count=1, source=None) -> "typing.Awaitable[list[tuple[bytes, float]]]")]
    fn sorted_set_zpopmax(key: String , count: u64) => Reply::Scored; {
        core::Command::new("zpopmax", "ZPOPMAX", true).key(key.into_bytes()).arg(count.to_string())
    }
    #[pyo3(signature = (keys, timeout, *, source=None) -> "typing.Awaitable[typing.Optional[tuple[str, bytes, float]]]")]
    fn sorted_set_bzpopmin(keys: Vec<String>, timeout: f64) => Reply::PoppedScored, blocking = true; {
        add_keys(core::Command::new("bzpopmin", "BZPOPMIN", true), keys)?.arg(timeout_arg(timeout)?)
    }
    #[pyo3(signature = (keys, timeout, *, source=None) -> "typing.Awaitable[typing.Optional[tuple[str, bytes, float]]]")]
    fn sorted_set_bzpopmax(keys: Vec<String>, timeout: f64) => Reply::PoppedScored, blocking = true; {
        add_keys(core::Command::new("bzpopmax", "BZPOPMAX", true), keys)?.arg(timeout_arg(timeout)?)
    }
    #[pyo3(signature = (keys, which, count, timeout, *, source=None) -> "typing.Awaitable[typing.Optional[tuple[str, list[tuple[bytes, float]]]]]")]
    fn sorted_set_bzmpop(keys: Vec<String>, which: String, count: u64, timeout: f64) => Reply::PoppedScoredMany, blocking = true; {
        let n = keys.len();
        let cmd = core::Command::new("bzmpop", "BZMPOP", true).arg(timeout_arg(timeout)?).arg(n.to_string());
        add_keys(cmd, keys)?.arg(choice(&which, &["MIN", "MAX"])?).arg("COUNT").arg(count.to_string())
    }
    #[pyo3(signature = (key, elements, *, source=None) -> "typing.Awaitable[bool]")]
    fn hyperloglog_pfadd(key: String, elements: Vec<Bound<'py, PyBytes>>) => Reply::Bool; {
        let mut cmd = core::Command::new("pfadd", "PFADD", true).key(key.into_bytes());
        for element in elements { cmd = cmd.arg(element.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[int]")]
    fn hyperloglog_pfcount(keys: Vec<String>) => Reply::Int; {
        add_keys(core::Command::new("pfcount", "PFCOUNT", false), keys)?
    }
    #[pyo3(signature = (destination, sources, *, source=None) -> "typing.Awaitable[None]")]
    fn hyperloglog_pfmerge(destination: String, sources: Vec<String>) => Reply::None; {
        let mut cmd = core::Command::new("pfmerge", "PFMERGE", true).key(destination.into_bytes());
        for source in sources { cmd = cmd.key(source.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, operations, *, source=None) -> "typing.Awaitable[list[typing.Optional[int]]]")]
    fn bitmap_bitfield(key: String, operations: Vec<String>) => Reply::OptionalIntList; {
        let mut cmd = core::Command::new("bitfield", "BITFIELD", true).key(key.into_bytes());
        for op in operations { cmd = cmd.arg(op.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, operations, *, source=None) -> "typing.Awaitable[list[typing.Optional[int]]]")]
    fn bitmap_bitfield_ro(key: String, operations: Vec<String>) => Reply::OptionalIntList; {
        let mut cmd = core::Command::new("bitfield_ro", "BITFIELD_RO", false).key(key.into_bytes());
        for op in operations { cmd = cmd.arg(op.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, start, stop, *, source=None) -> "typing.Awaitable[int]")]
    fn sorted_set_zremrangebyrank(key: String, start: i64, stop: i64) => Reply::Int; {
        core::Command::new("zremrangebyrank", "ZREMRANGEBYRANK", true).key(key.into_bytes()).arg(start.to_string()).arg(stop.to_string())
    }
    #[pyo3(signature = (destination, keys, *, weights=None, aggregate=None, source=None) -> "typing.Awaitable[int]")]
    fn sorted_set_zinterstore(destination: String, keys: Vec<String> , weights: Option<Vec<f64>>, aggregate: Option<String>) => Reply::Int; {
        let n = keys.len();
        let mut cmd = add_keys(core::Command::new("zinterstore", "ZINTERSTORE", true).key(destination.into_bytes()).arg(n.to_string()), keys)?;
        if let Some(weights) = weights {
            if weights.len() != n { return Err(PyValueError::new_err("one weight is required per key")); }
            cmd = cmd.arg("WEIGHTS"); for weight in weights { cmd = cmd.arg(weight.to_string()); }
        }
        if let Some(aggregate) = aggregate { cmd = cmd.arg("AGGREGATE").arg(choice(&aggregate, &["SUM", "MIN", "MAX"])?); }
        cmd
    }
    #[pyo3(signature = (destination, keys, *, weights=None, aggregate=None, source=None) -> "typing.Awaitable[int]")]
    fn sorted_set_zunionstore(destination: String, keys: Vec<String> , weights: Option<Vec<f64>>, aggregate: Option<String>) => Reply::Int; {
        let n = keys.len();
        let mut cmd = add_keys(core::Command::new("zunionstore", "ZUNIONSTORE", true).key(destination.into_bytes()).arg(n.to_string()), keys)?;
        if let Some(weights) = weights {
            if weights.len() != n { return Err(PyValueError::new_err("one weight is required per key")); }
            cmd = cmd.arg("WEIGHTS"); for weight in weights { cmd = cmd.arg(weight.to_string()); }
        }
        if let Some(aggregate) = aggregate { cmd = cmd.arg("AGGREGATE").arg(choice(&aggregate, &["SUM", "MIN", "MAX"])?); }
        cmd
    }
    #[pyo3(signature = (key, members, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn geo_geopos(key: String, members: Vec<Bound<'py, PyBytes>>) => Reply::Raw; {
        let mut cmd = core::Command::new("geopos", "GEOPOS", false).key(key.into_bytes());
        for member in members { cmd = cmd.arg(member.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, members, *, source=None) -> "typing.Awaitable[list[typing.Optional[bytes]]]")]
    fn geo_geohash(key: String, members: Vec<Bound<'py, PyBytes>>) => Reply::OptionalBytesList; {
        let mut cmd = core::Command::new("geohash", "GEOHASH", false).key(key.into_bytes());
        for member in members { cmd = cmd.arg(member.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, member1, member2, *, unit="m", source=None) -> "typing.Awaitable[typing.Optional[float]]")]
    fn geo_geodist(key: String, member1: Bound<'py, PyBytes>, member2: Bound<'py, PyBytes> , unit: &str) => Reply::OptionalFloat; {
        core::Command::new("geodist", "GEODIST", false).key(key.into_bytes()).arg(member1.as_bytes()).arg(member2.as_bytes()).arg(choice(unit, &["M", "KM", "MI", "FT"])?.to_ascii_lowercase())
    }
    #[pyo3(signature = (key, items, *, nx=false, xx=false, ch=false, source=None) -> "typing.Awaitable[int]")]
    fn geo_geoadd(key: String, items: Vec<(f64, f64, Bound<'py, PyBytes>)> , nx: bool, xx: bool, ch: bool) => Reply::Int; {
        if items.is_empty() { return Err(PyValueError::new_err("items must not be empty")); }
        if nx && xx { return Err(PyValueError::new_err("nx and xx are mutually exclusive")); }
        let mut cmd = core::Command::new("geoadd", "GEOADD", true).key(key.into_bytes());
        if nx { cmd = cmd.arg("NX"); }
        if xx { cmd = cmd.arg("XX"); }
        if ch { cmd = cmd.arg("CH"); }
        for (longitude, latitude, member) in items { cmd = cmd.arg(longitude.to_string()).arg(latitude.to_string()).arg(member.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, longitude, latitude, radius, *, unit="m", count=None, any=false, order=None, withcoord=false, withdist=false, withhash=false, store=None, storedist=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn geo_georadius(key: String, longitude: f64, latitude: f64, radius: f64 , unit: &str, count: Option<u64>, any: bool, order: Option<String>, withcoord: bool, withdist: bool, withhash: bool, store: Option<String>, storedist: Option<String>) => Reply::Raw; {
        let mut cmd = core::Command::new("georadius", "GEORADIUS", true).key(key.into_bytes()).arg(longitude.to_string()).arg(latitude.to_string()).arg(radius.to_string()).arg(choice(unit, &["M", "KM", "MI", "FT"])?.to_ascii_lowercase());
        if store.is_some() && storedist.is_some() { return Err(PyValueError::new_err("store and storedist are mutually exclusive")); }
        if (store.is_some() || storedist.is_some()) && (withcoord || withdist || withhash) { return Err(PyValueError::new_err("STORE cannot be combined with reply options")); }
        cmd = geo_options(cmd, count, any, order, withcoord, withdist, withhash)?;
        if let Some(key) = store { cmd = cmd.arg("STORE").key(key.into_bytes()); }
        if let Some(key) = storedist { cmd = cmd.arg("STOREDIST").key(key.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, member, radius, *, unit="m", count=None, any=false, order=None, withcoord=false, withdist=false, withhash=false, store=None, storedist=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn geo_georadiusbymember(key: String, member: Bound<'py, PyBytes>, radius: f64 , unit: &str, count: Option<u64>, any: bool, order: Option<String>, withcoord: bool, withdist: bool, withhash: bool, store: Option<String>, storedist: Option<String>) => Reply::Raw; {
        let mut cmd = core::Command::new("georadiusbymember", "GEORADIUSBYMEMBER", true).key(key.into_bytes()).arg(member.as_bytes()).arg(radius.to_string()).arg(choice(unit, &["M", "KM", "MI", "FT"])?.to_ascii_lowercase());
        if store.is_some() && storedist.is_some() { return Err(PyValueError::new_err("store and storedist are mutually exclusive")); }
        if (store.is_some() || storedist.is_some()) && (withcoord || withdist || withhash) { return Err(PyValueError::new_err("STORE cannot be combined with reply options")); }
        cmd = geo_options(cmd, count, any, order, withcoord, withdist, withhash)?;
        if let Some(key) = store { cmd = cmd.arg("STORE").key(key.into_bytes()); }
        if let Some(key) = storedist { cmd = cmd.arg("STOREDIST").key(key.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, *, member=None, longitude=None, latitude=None, radius=None, width=None, height=None, unit="m", count=None, any=false, order=None, withcoord=false, withdist=false, withhash=false, source=None) -> "typing.Awaitable[typing.Any]")]
    fn geo_geosearch(key: String , member: Option<Bound<'py, PyBytes>>, longitude: Option<f64>, latitude: Option<f64>, radius: Option<f64>, width: Option<f64>, height: Option<f64>, unit: &str, count: Option<u64>, any: bool, order: Option<String>, withcoord: bool, withdist: bool, withhash: bool) => Reply::Raw; {
        let cmd = core::Command::new("geosearch", "GEOSEARCH", false).key(key.into_bytes());
        let cmd = geo_search(cmd, member, longitude, latitude, GeoSearchArea { radius, width, height, unit })?;
        geo_options(cmd, count, any, order, withcoord, withdist, withhash)?
    }
    #[pyo3(signature = (destination, key, *, member=None, longitude=None, latitude=None, radius=None, width=None, height=None, unit="m", count=None, any=false, order=None, storedist=false, source=None) -> "typing.Awaitable[int]")]
    fn geo_geosearchstore(destination: String, key: String , member: Option<Bound<'py, PyBytes>>, longitude: Option<f64>, latitude: Option<f64>, radius: Option<f64>, width: Option<f64>, height: Option<f64>, unit: &str, count: Option<u64>, any: bool, order: Option<String>, storedist: bool) => Reply::Int; {
        let cmd = core::Command::new("geosearchstore", "GEOSEARCHSTORE", true).key(destination.into_bytes()).key(key.into_bytes());
        let cmd = geo_search(cmd, member, longitude, latitude, GeoSearchArea { radius, width, height, unit })?;
        let cmd = geo_options(cmd, count, any, order, false, false, false)?;
        if storedist { cmd.arg("STOREDIST") } else { cmd }
    }
    #[pyo3(signature = (key, *, paths=None, indent=None, newline=None, space=None, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn json_get(key: String , paths: Option<Vec<String>>, indent: Option<String>, newline: Option<String>, space: Option<String>) => Reply::OptionalBytes; {
        let mut cmd = core::Command::new("json.get", "JSON.GET", false).key(key.into_bytes());
        cmd = option(option(option(cmd, "INDENT", indent), "NEWLINE", newline), "SPACE", space);
        if let Some(paths) = paths { cmd = strings(cmd, paths)?; }
        cmd
    }
    #[pyo3(signature = (keys, path, *, source=None) -> "typing.Awaitable[list[typing.Optional[bytes]]]")]
    fn json_mget(keys: Vec<String>, path: String) => Reply::OptionalBytesList; {
        add_keys(core::Command::new("json.mget", "JSON.MGET", false), keys)?.arg(path.into_bytes())
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_type(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.type", "JSON.TYPE", false).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_strlen(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.strlen", "JSON.STRLEN", false).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_objkeys(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.objkeys", "JSON.OBJKEYS", false).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_objlen(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.objlen", "JSON.OBJLEN", false).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_arrlen(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.arrlen", "JSON.ARRLEN", false).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_delete(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.del", "JSON.DEL", true).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_forget(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.forget", "JSON.FORGET", true).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_clear(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.clear", "JSON.CLEAR", true).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, *, path="$", source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_toggle(key: String , path: &str) => Reply::Raw; {
        core::Command::new("json.toggle", "JSON.TOGGLE", true).key(key.into_bytes()).arg(path)
    }
    #[pyo3(signature = (key, path, value, *, condition=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_set(key: String, path: String, value: String , condition: Option<String>) => Reply::Raw; {
        let cmd = core::Command::new("json.set", "JSON.SET", true).key(key.into_bytes()).arg(path.into_bytes()).arg(value.into_bytes());
        match condition { Some(c) => cmd.arg(choice(&c, &["NX", "XX"])?), None => cmd }
    }
    #[pyo3(signature = (key, path, value, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_merge(key: String, path: String, value: String) => Reply::Raw; {
        core::Command::new("json.merge", "JSON.MERGE", true).key(key.into_bytes()).arg(path.into_bytes()).arg(value.into_bytes())
    }
    #[pyo3(signature = (items, *, source=None) -> "typing.Awaitable[None]")]
    fn json_mset(items: Vec<(String, String, String)>) => Reply::None; {
        if items.is_empty() { return Err(PyValueError::new_err("items must not be empty")); }
        let mut cmd = core::Command::new("json.mset", "JSON.MSET", true);
        for (key, path, value) in items { cmd = cmd.key(key.into_bytes()).arg(path.into_bytes()).arg(value.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, path, number, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_numincrby(key: String, path: String, number: f64) => Reply::Raw; {
        core::Command::new("json.numincrby", "JSON.NUMINCRBY", true).key(key.into_bytes()).arg(path.into_bytes()).arg(number.to_string())
    }
    #[pyo3(signature = (key, path, number, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_nummultby(key: String, path: String, number: f64) => Reply::Raw; {
        core::Command::new("json.nummultby", "JSON.NUMMULTBY", true).key(key.into_bytes()).arg(path.into_bytes()).arg(number.to_string())
    }
    #[pyo3(signature = (key, path, value, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_strappend(key: String, path: String, value: String) => Reply::Raw; {
        core::Command::new("json.strappend", "JSON.STRAPPEND", true).key(key.into_bytes()).arg(path.into_bytes()).arg(value.into_bytes())
    }
    #[pyo3(signature = (key, path, values, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_arrappend(key: String, path: String, values: Vec<String>) => Reply::Raw; {
        strings(core::Command::new("json.arrappend", "JSON.ARRAPPEND", true).key(key.into_bytes()).arg(path.into_bytes()), values)?
    }
    #[pyo3(signature = (key, path, index, values, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_arrinsert(key: String, path: String, index: i64, values: Vec<String>) => Reply::Raw; {
        strings(core::Command::new("json.arrinsert", "JSON.ARRINSERT", true).key(key.into_bytes()).arg(path.into_bytes()).arg(index.to_string()), values)?
    }
    #[pyo3(signature = (key, path, value, *, start=None, stop=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_arrindex(key: String, path: String, value: String , start: Option<i64>, stop: Option<i64>) => Reply::Raw; {
        if stop.is_some() && start.is_none() { return Err(PyValueError::new_err("stop requires start")); }
        let mut cmd = core::Command::new("json.arrindex", "JSON.ARRINDEX", false).key(key.into_bytes()).arg(path.into_bytes()).arg(value.into_bytes());
        if let Some(v) = start { cmd = cmd.arg(v.to_string()); }
        if let Some(v) = stop { cmd = cmd.arg(v.to_string()); }
        cmd
    }
    #[pyo3(signature = (key, *, path="$", index=-1, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_arrpop(key: String , path: &str, index: i64) => Reply::Raw; {
        core::Command::new("json.arrpop", "JSON.ARRPOP", true).key(key.into_bytes()).arg(path).arg(index.to_string())
    }
    #[pyo3(signature = (key, path, start, stop, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn json_arrtrim(key: String, path: String, start: i64, stop: i64) => Reply::Raw; {
        core::Command::new("json.arrtrim", "JSON.ARRTRIM", true).key(key.into_bytes()).arg(path.into_bytes()).arg(start.to_string()).arg(stop.to_string())
    }
    #[pyo3(signature = (key, start, end, *, count=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn stream_xrange(key: String, start: String, end: String , count: Option<u64>) => Reply::Raw; {
        option(core::Command::new("xrange", "XRANGE", false).key(key.into_bytes()).arg(start.into_bytes()).arg(end.into_bytes()), "COUNT", count)
    }
    #[pyo3(signature = (key, end, start, *, count=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn stream_xrevrange(key: String, end: String, start: String , count: Option<u64>) => Reply::Raw; {
        option(core::Command::new("xrevrange", "XREVRANGE", false).key(key.into_bytes()).arg(end.into_bytes()).arg(start.into_bytes()), "COUNT", count)
    }
    #[pyo3(signature = (key, *, source=None) -> "typing.Awaitable[int]")]
    fn stream_xlen(key: String) => Reply::Int; {
        core::Command::new("xlen", "XLEN", false).key(key.into_bytes())
    }
    #[pyo3(signature = (streams, *, count=None, block_ms=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn stream_xread(streams: Vec<(String, String)> , count: Option<u64>, block_ms: Option<u64>) => Reply::Streams, blocking = block_ms.is_some(); {
        let mut cmd = core::Command::new("xread", "XREAD", false);
        cmd = option(option(cmd, "COUNT", count), "BLOCK", block_ms);
        if streams.is_empty() { return Err(PyValueError::new_err("streams must not be empty")); }
        cmd = cmd.arg("STREAMS");
        for (key, _) in &streams { cmd = cmd.key(key.as_bytes()); }
        for (_, id) in streams { cmd = cmd.arg(id.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (group, consumer, streams, *, count=None, block_ms=None, noack=false, source=None) -> "typing.Awaitable[typing.Any]")]
    fn stream_xreadgroup(group: String, consumer: String, streams: Vec<(String, String)> , count: Option<u64>, block_ms: Option<u64>, noack: bool) => Reply::Streams, blocking = block_ms.is_some(); {
        let mut cmd = core::Command::new("xreadgroup", "XREADGROUP", true);
        cmd = cmd.arg("GROUP").arg(group.into_bytes()).arg(consumer.into_bytes());
        cmd = option(option(cmd, "COUNT", count), "BLOCK", block_ms);
        if noack { cmd = cmd.arg("NOACK"); }
        if streams.is_empty() { return Err(PyValueError::new_err("streams must not be empty")); }
        cmd = cmd.arg("STREAMS");
        for (key, _) in &streams { cmd = cmd.key(key.as_bytes()); }
        for (_, id) in streams { cmd = cmd.arg(id.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, group, *, start=None, end=None, count=None, consumer=None, idle_ms=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn stream_xpending(key: String, group: String , start: Option<String>, end: Option<String>, count: Option<u64>, consumer: Option<String>, idle_ms: Option<u64>) => Reply::Raw; {
        let mut cmd = core::Command::new("xpending", "XPENDING", false).key(key.into_bytes()).arg(group.into_bytes());
        if start.is_some() != end.is_some() || start.is_some() != count.is_some() { return Err(PyValueError::new_err("start, end and count must be supplied together")); }
        if start.is_none() && (consumer.is_some() || idle_ms.is_some()) { return Err(PyValueError::new_err("consumer and idle_ms require a range")); }
        cmd = option(cmd, "IDLE", idle_ms);
        if let (Some(start), Some(end), Some(count)) = (start, end, count) { cmd = cmd.arg(start.into_bytes()).arg(end.into_bytes()).arg(count.to_string()); }
        if let Some(consumer) = consumer { cmd = cmd.arg(consumer.into_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, *, full=false, count=None, source=None) -> "typing.Awaitable[typing.Any]")]
    fn stream_xinfo_stream(key: String , full: bool, count: Option<u64>) => Reply::Raw; {
        if count.is_some() && !full { return Err(PyValueError::new_err("count requires full")); }
        let mut cmd = core::Command::new("xinfo", "XINFO", false).arg("STREAM").key(key.into_bytes());
        if full { cmd = option(cmd.arg("FULL"), "COUNT", count); }
        cmd
    }
    #[pyo3(signature = (key, items, *, id="*", nomkstream=false, maxlen=None, minid=None, approximate=false, limit=None, source=None) -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn stream_xadd(key: String, items: Vec<(String, Bound<'py, PyBytes>)> , id: &str, nomkstream: bool, maxlen: Option<u64>, minid: Option<String>, approximate: bool, limit: Option<u64>) => Reply::OptionalBytes; {
        if items.is_empty() { return Err(PyValueError::new_err("items must not be empty")); }
        let mut cmd = core::Command::new("xadd", "XADD", true).key(key.into_bytes());
        if nomkstream { cmd = cmd.arg("NOMKSTREAM"); }
        cmd = stream_trim(cmd, maxlen, minid, approximate, limit)?;
        cmd = cmd.arg(id);
        for (field, value) in items { cmd = cmd.arg(field.into_bytes()).arg(value.as_bytes()); }
        cmd
    }
    #[pyo3(signature = (key, ids, *, source=None) -> "typing.Awaitable[int]")]
    fn stream_xdel(key: String, ids: Vec<String>) => Reply::Int; {
        strings(core::Command::new("xdel", "XDEL", true).key(key.into_bytes()), ids)?
    }
    #[pyo3(signature = (key, group, ids, *, source=None) -> "typing.Awaitable[int]")]
    fn stream_xack(key: String, group: String, ids: Vec<String>) => Reply::Int; {
        strings(core::Command::new("xack", "XACK", true).key(key.into_bytes()).arg(group.into_bytes()), ids)?
    }
    #[pyo3(signature = (key, *, maxlen=None, minid=None, approximate=false, limit=None, source=None) -> "typing.Awaitable[int]")]
    fn stream_xtrim(key: String , maxlen: Option<u64>, minid: Option<String>, approximate: bool, limit: Option<u64>) => Reply::Int; {
        if maxlen.is_none() && minid.is_none() { return Err(PyValueError::new_err("maxlen or minid is required")); }
        stream_trim(core::Command::new("xtrim", "XTRIM", true).key(key.into_bytes()), maxlen, minid, approximate, limit)?
    }
    #[pyo3(signature = (key, group, *, id="$", mkstream=false, entries_read=None, source=None) -> "typing.Awaitable[None]")]
    fn stream_xgroup_create(key: String, group: String , id: &str, mkstream: bool, entries_read: Option<i64>) => Reply::None; {
        let mut cmd = core::Command::new("xgroup", "XGROUP", true).arg("CREATE").key(key.into_bytes()).arg(group.into_bytes()).arg(id);
        if mkstream { cmd = cmd.arg("MKSTREAM"); }
        option(cmd, "ENTRIESREAD", entries_read)
    }
    #[pyo3(signature = (key, group, *, source=None) -> "typing.Awaitable[bool]")]
    fn stream_xgroup_destroy(key: String, group: String) => Reply::Bool; {
        core::Command::new("xgroup", "XGROUP", true).arg("DESTROY").key(key.into_bytes()).arg(group.into_bytes())
    }
    #[pyo3(signature = (key, group, consumer, min_idle_ms, ids, *, idle_ms=None, time_ms=None, retrycount=None, force=false, justid=false, source=None) -> "typing.Awaitable[typing.Any]")]
    fn stream_xclaim(key: String, group: String, consumer: String, min_idle_ms: u64, ids: Vec<String> , idle_ms: Option<u64>, time_ms: Option<u64>, retrycount: Option<u64>, force: bool, justid: bool) => Reply::Raw; {
        if idle_ms.is_some() && time_ms.is_some() { return Err(PyValueError::new_err("idle_ms and time_ms are mutually exclusive")); }
        let cmd = strings(core::Command::new("xclaim", "XCLAIM", true).key(key.into_bytes()).arg(group.into_bytes()).arg(consumer.into_bytes()).arg(min_idle_ms.to_string()), ids)?;
        let mut cmd = option(option(option(cmd, "IDLE", idle_ms), "TIME", time_ms), "RETRYCOUNT", retrycount);
        if force { cmd = cmd.arg("FORCE"); }
        if justid { cmd = cmd.arg("JUSTID"); }
        cmd
    }
    #[pyo3(signature = (key, group, consumer, min_idle_ms, start, *, count=None, justid=false, source=None) -> "typing.Awaitable[typing.Any]")]
    fn stream_xautoclaim(key: String, group: String, consumer: String, min_idle_ms: u64, start: String , count: Option<u64>, justid: bool) => Reply::Raw; {
        let cmd = core::Command::new("xautoclaim", "XAUTOCLAIM", true).key(key.into_bytes()).arg(group.into_bytes()).arg(consumer.into_bytes()).arg(min_idle_ms.to_string()).arg(start.into_bytes());
        let cmd = option(cmd, "COUNT", count);
        if justid { cmd.arg("JUSTID") } else { cmd }
    }
    #[pyo3(signature = (channel, message, *, source=None) -> "typing.Awaitable[int]")]
    fn pubsub_publish(channel: String, message: Bound<'py, PyBytes>) => Reply::Int; {
        core::Command::new("publish", "PUBLISH", true).key(channel.into_bytes()).arg(message.as_bytes())
    }
    @extra
    /// A handle that can only read: from the primary if `primary`, and
    /// otherwise from a read replica where the database has a read-only pool
    /// on one. Its commands that write are refused before they are sent.
    #[pyo3(signature = (*, primary=false) -> "RedisDatabase")]
    fn read(&self, primary: bool) -> Self {
        let access = match primary {
            true => core::Access::ReadPrimary,
            false => core::Access::Read,
        };
        Self { state: self.state.clone(), access, mode: self.mode.clone() }
    }

    /// Any command, by its name, with each argument marked as a key or not:
    /// checked by the core against Redis's command table before it is sent.
    #[pyo3(signature = (name, args, *, source=None) -> "typing.Awaitable[typing.Any]")]
    fn command<'py>(&self, py: Python<'py>, name: String, args: Vec<(bool, Vec<u8>)>, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        let mut cmd = core::Command::raw(&name);
        for (key, arg) in args {
            cmd = if key { cmd.key(arg) } else { cmd.arg(arg) };
        }
        self.execute(py, cmd, Reply::Raw, source, false)
    }

    /// A Lua script: by its hash (`EVALSHA`) or its source (`EVAL`), the
    /// read-only forms for a script that only reads.
    #[pyo3(signature = (body, keys, args, *, by_hash, read_only, source=None) -> "typing.Awaitable[typing.Any]")]
    #[allow(clippy::too_many_arguments)]
    fn script<'py>(&self, py: Python<'py>, body: Vec<u8>, keys: Vec<String>, args: Vec<Vec<u8>>, by_hash: bool, read_only: bool, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        let name = match (by_hash, read_only) {
            (true, false) => "EVALSHA",
            (true, true) => "EVALSHA_RO",
            (false, false) => "EVAL",
            (false, true) => "EVAL_RO",
        };
        let mut cmd = core::Command::new("script", name, !read_only).arg(body).arg(keys.len().to_string());
        for key in keys { cmd = cmd.key(key.into_bytes()); }
        for arg in args { cmd = cmd.arg(arg); }
        self.execute(py, cmd, Reply::Raw, source, false)
    }

    /// Takes a connection out of the pool: a handle whose commands run on it.
    #[pyo3(signature = (*, source=None) -> "typing.Awaitable[RedisDatabase]")]
    fn acquire<'py>(&self, py: Python<'py>, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        if self.read_only() || !matches!(self.mode, Mode::Pool) {
            return Err(to_pyerr("connections can only be acquired from a writable Redis pool handle"));
        }
        let database = self.clone();
        let parent = parent_context(source);
        future_into_py(py, async move {
            let conn = database.client()?.acquire().await.map_err(redis_err)?;
            Ok(RedisDatabase {
                state: database.state.clone(),
                access: core::Access::ReadWrite,
                mode: Mode::Conn(Arc::new(tokio::sync::Mutex::new(Some(conn)))),
            })
        }.with_context(parent))
    }

    /// A batch: a handle whose commands are queued, each returning its index,
    /// until `execute_batch`. On a connection, it runs there.
    #[pyo3(signature = () -> "RedisDatabase")]
    fn batch(&self) -> PyResult<Self> {
        let on = match &self.mode {
            _ if self.read_only() => return Err(to_pyerr("cannot create a batch from a read-only Redis handle")),
            Mode::Pool => None,
            Mode::Conn(held) => Some(held.clone()),
            Mode::Batch(_) => return Err(to_pyerr("cannot create a batch from another batch")),
        };
        Ok(Self {
            state: self.state.clone(),
            access: core::Access::ReadWrite,
            mode: Mode::Batch(Arc::new(Batch { queued: Default::default(), on })),
        })
    }

    /// Runs the queued commands in one round trip, as a transaction if
    /// `atomic`, emptying the batch. Each command's reply converts as it would
    /// have alone; one the server rejected is its `ServerError`, and one
    /// that doesn't convert the error it raised, as values. `None` for a
    /// transaction on a connection that didn't run because a watched key
    /// changed.
    #[pyo3(signature = (atomic, *, source=None) -> "typing.Awaitable[typing.Optional[list[typing.Any]]]")]
    fn execute_batch<'py>(&self, py: Python<'py>, atomic: bool, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        let Mode::Batch(batch) = &self.mode else {
            return Err(to_pyerr("not a batch"));
        };
        let queued = std::mem::take(&mut *batch.queued.lock().unwrap());
        let on = batch.on.clone();
        let database = self.clone();
        let parent = parent_context(source);
        future_into_py(py, async move {
            let (commands, replies): (Vec<_>, Vec<_>) = queued.into_iter().unzip();
            let values = match &on {
                None => Some(database.client()?.execute_each(&commands, atomic).await.map_err(redis_err)?),
                Some(held) => {
                    let mut conn = held.lock().await;
                    held_conn(&mut conn)?.execute_each(&commands, atomic).await.map_err(redis_err)?
                }
            };
            let prefix = database.client()?.key_prefix();
            crate::aio::attach_or_err(|py| -> PyResult<Py<PyAny>> {
                let Some(values) = values else {
                    return Ok(py.None());
                };
                let list = PyList::empty(py);
                for (value, reply) in values.into_iter().zip(replies) {
                    let item = match value {
                        Value::ServerError(err) => {
                            let message = match err.details() {
                                Some(details) => format!("{} {details}", err.code()),
                                None => err.code().to_string(),
                            };
                            server_error(message).into_value(py).into_any()
                        }
                        value => match reply.convert(py, value, prefix) {
                            Ok(item) => item,
                            Err(err) => err.into_value(py).into_any(),
                        },
                    };
                    list.append(item)?;
                }
                Ok(list.into_any().unbind())
            })
        }.with_context(parent))
    }

    /// Watches `keys` on a held connection: a transaction on it then does
    /// nothing if any of them has changed.
    #[pyo3(signature = (keys, *, source=None) -> "typing.Awaitable[None]")]
    fn watch<'py>(&self, py: Python<'py>, keys: Vec<String>, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        let held = self.held()?;
        let parent = parent_context(source);
        future_into_py(py, async move {
            let keys: Vec<Vec<u8>> = keys.into_iter().map(String::into_bytes).collect();
            let mut conn = held.lock().await;
            held_conn(&mut conn)?.watch(&keys).await.map_err(redis_err)?;
            // `()` would resolve to an empty tuple, not None.
            crate::aio::attach_or_err(|py| Ok(py.None()))
        }.with_context(parent))
    }

    /// Stops watching every key on a held connection.
    #[pyo3(signature = (*, source=None) -> "typing.Awaitable[None]")]
    fn unwatch<'py>(&self, py: Python<'py>, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        let held = self.held()?;
        let parent = parent_context(source);
        future_into_py(py, async move {
            let mut conn = held.lock().await;
            held_conn(&mut conn)?.unwatch().await.map_err(redis_err)?;
            // `()` would resolve to an empty tuple, not None.
            crate::aio::attach_or_err(|py| Ok(py.None()))
        }.with_context(parent))
    }

    /// Returns a held connection to its pool, unwatching what it still
    /// watches. Dropped on the runtime, which the unwatching is spawned on.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn release<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let held = self.held()?;
        future_into_py(py, async move {
            held.lock().await.take();
            // `()` would resolve to an empty tuple, not None.
            crate::aio::attach_or_err(|py| Ok(py.None()))
        })
    }

    #[pyo3(signature = () -> "RedisDatabase")]
    fn write(&self) -> PyResult<Self> {
        if self.read_only() { return Err(to_pyerr("cannot upgrade a read-only Redis handle")); }
        Ok(self.clone())
    }

    /// Direct server URL; external clients do not apply Encore key prefixes.
    #[pyo3(signature = () -> "str")]
    fn connection_string(&self) -> PyResult<String> {
        // Initializing the pooled client requires a Tokio reactor.
        let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
        if self.read_only() { return Err(to_pyerr("a read-only handle cannot expose read-write connection credentials")); }
        Ok(self.client()?.connection_url())
    }

    #[pyo3(signature = (channels, *, source=None) -> "typing.Awaitable[RedisSubscription]")]
    fn pubsub_subscribe<'py>(&self, py: Python<'py>, channels: Vec<String>, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        self.subscribe(py, channels, Vec::new(), source)
    }

    #[pyo3(signature = (patterns, *, source=None) -> "typing.Awaitable[RedisSubscription]")]
    fn pubsub_psubscribe<'py>(&self, py: Python<'py>, patterns: Vec<String>, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        self.subscribe(py, Vec::new(), patterns, source)
    }
}
