// This code is a Rust port of lua-cmsgpack 0.4.0 as Redis bundles it
// (deps/lua/src/lua_cmsgpack.c), Copyright (C) 2012 Salvatore Sanfilippo,
// originally licensed under the MIT License. See LUA_CMSGPACK_LICENSE.txt for
// the original license.

//! `cmsgpack`, the MessagePack library in Redis's Lua sandbox.
//!
//! It works on the raw Lua stack, as the C original does, because that is
//! what decides where Redis fails: Lua's limit on how many stack slots one C
//! call may use is what bounds both the number of objects `unpack` returns and
//! how deeply its input nests, and errors reach the script as the same plain
//! strings, with `'?'` or the function's name in argument errors as Lua
//! reports them.
//!
//! A Lua error unwinds with longjmp, which must not cross a Rust frame that
//! still owns something to drop, and Lua can raise one from inside any call
//! that allocates: a finalizer that fails runs there, and so does a memory
//! limit. So each entry point checks its arguments as Redis does, then runs
//! its body, a second C function, under `lua_pcall`, with the buffers the
//! body works in owned by the entry point. Whatever the body raises, or Lua
//! raises inside it, unwinds no further than that call, and the entry point
//! drops the buffers before raising it again. The body is called with exactly
//! the entry point's arguments, so its stack holds what Redis's one function
//! does, and runs out of slots where Redis's does.

use std::ffi::{CStr, c_int, c_void};

use mlua::ffi::{self, lua_Integer, lua_State};
use mlua::prelude::*;

/// Past this many levels a table packs as nil, so that a table which contains
/// itself still packs.
const MAX_NESTING: c_int = 16;

/// Install `cmsgpack` as a global.
pub(super) fn install(lua: &Lua) -> LuaResult<()> {
    let module = lua.create_table()?;
    let functions: [(&str, ffi::lua_CFunction, ffi::lua_CFunction); 4] = [
        ("pack", pack, pack_body),
        ("unpack", unpack, unpack_body),
        ("unpack_one", unpack_one, unpack_body),
        ("unpack_limit", unpack_limit, unpack_body),
    ];
    for (name, entry, body) in functions {
        // The entry point closes over its body, which has one upvalue for the
        // Scratch of the call running it.
        // SAFETY: each function keeps to the Lua C API's stack discipline, and
        // raises errors only from frames that own nothing.
        let function: LuaFunction = unsafe {
            lua.exec_raw((), |state| {
                ffi::lua_pushnil(state);
                ffi::lua_pushcclosure(state, body, 1);
                ffi::lua_pushcclosure(state, entry, 1);
            })
        }?;
        module.set(name, function)?;
    }
    module.set("_NAME", "cmsgpack")?;
    module.set("_VERSION", "lua-cmsgpack 0.4.0")?;
    module.set("_COPYRIGHT", "Copyright (C) 2012, Salvatore Sanfilippo")?;
    module.set("_DESCRIPTION", "MessagePack C implementation for Lua")?;
    lua.globals().set("cmsgpack", module)
}

/// An error to raise, with the message Redis raises for it.
#[derive(Clone, Copy)]
enum Fail {
    MissingBytes,
    BadFormat,
    StackOverflow(&'static CStr),
    NilIndex,
    NanIndex,
}

/// Raise `fail` as a Lua error. Nothing owned may be live in any Rust frame
/// between here and the Lua call that is unwound to.
unsafe fn raise(state: *mut lua_State, fail: Fail) -> ! {
    let msg = match fail {
        Fail::MissingBytes => c"Missing bytes in input.",
        Fail::BadFormat => c"Bad data format in input.",
        Fail::StackOverflow(msg) => msg,
        Fail::NilIndex => c"table index is nil",
        Fail::NanIndex => c"table index is NaN",
    };
    unsafe {
        // The error discards this call's stack anyway, and a decode that ran
        // out of slots leaves none for building the message.
        ffi::lua_settop(state, 0);
        // luaL_error prefixes the position of the running function, which for
        // a C function is nothing, so the message arrives as Redis's does.
        ffi::luaL_error(state, c"%s".as_ptr(), msg.as_ptr());
    }
    unreachable!("luaL_error returned")
}

/// What a body works in, owned by the entry point that runs it.
#[derive(Default)]
struct Scratch {
    buf: Vec<u8>,
    open: Vec<Open>,
    limit: lua_Integer,
    offset: lua_Integer,
}

/// Run the entry point's body, its upvalue, on the values on the stack, under
/// `lua_pcall`, and return how many results it leaves in their place. If the
/// body fails, `scratch` is dropped and the error raised again.
unsafe fn run_body(state: *mut lua_State, mut scratch: Scratch) -> c_int {
    // None of these calls allocate, so none can raise while `scratch` is live
    // outside the protected call.
    let status = unsafe {
        let nargs = ffi::lua_gettop(state);
        ffi::lua_pushvalue(state, ffi::lua_upvalueindex(1));
        ffi::lua_pushlightuserdata(state, (&raw mut scratch).cast::<c_void>());
        ffi::lua_setupvalue(state, -2, 1);
        ffi::lua_insert(state, 1);
        ffi::lua_pcall(state, nargs, ffi::LUA_MULTRET, 0)
    };
    drop(scratch);
    unsafe {
        if status != 0 {
            ffi::lua_error(state);
        }
        ffi::lua_gettop(state)
    }
}

/// The Scratch of the call running this body.
unsafe fn scratch<'a>(state: *mut lua_State) -> &'a mut Scratch {
    unsafe { &mut *ffi::lua_touserdata(state, ffi::lua_upvalueindex(1)).cast::<Scratch>() }
}

/// Ask for `n` more stack slots, failing as luaL_checkstack does when the call
/// already holds as many as Lua allows.
unsafe fn check_stack(state: *mut lua_State, n: c_int, msg: &'static CStr) -> Result<(), Fail> {
    if unsafe { ffi::lua_checkstack(state, n) } == 0 {
        return Err(Fail::StackOverflow(msg));
    }
    Ok(())
}

// ── Encoding ─────────────────────────────────────────────────────────

/// `cmsgpack.pack(...)`: every argument packed, as one string.
unsafe extern "C-unwind" fn pack(state: *mut lua_State) -> c_int {
    unsafe {
        let nargs = ffi::lua_gettop(state);
        if nargs == 0 {
            ffi::luaL_argerror(state, 0, c"MessagePack pack needs input.".as_ptr());
        }
        if ffi::lua_checkstack(state, nargs) == 0 {
            ffi::luaL_argerror(
                state,
                0,
                c"Too many arguments for MessagePack pack.".as_ptr(),
            );
        }
        run_body(state, Scratch::default())
    }
}

unsafe extern "C-unwind" fn pack_body(state: *mut lua_State) -> c_int {
    unsafe {
        let scratch = scratch(state);
        let nargs = ffi::lua_gettop(state);
        if let Err(fail) = pack_args(state, nargs, &mut scratch.buf) {
            raise(state, fail);
        }
        ffi::lua_concat(state, nargs);
        1
    }
}

/// Push one packed string per argument.
unsafe fn pack_args(state: *mut lua_State, nargs: c_int, buf: &mut Vec<u8>) -> Result<(), Fail> {
    for i in 1..=nargs {
        buf.clear();
        unsafe {
            check_stack(state, 1, c"stack overflow (in function mp_check)")?;
            ffi::lua_pushvalue(state, i);
            encode(state, buf, 0)?;
            ffi::lua_pushlstring(state, buf.as_ptr().cast(), buf.len());
        }
    }
    Ok(())
}

/// Pack the value on top of the stack and pop it.
unsafe fn encode(state: *mut lua_State, buf: &mut Vec<u8>, level: c_int) -> Result<(), Fail> {
    unsafe {
        let mut ty = ffi::lua_type(state, -1);
        if ty == ffi::LUA_TTABLE && level == MAX_NESTING {
            ty = ffi::LUA_TNIL;
        }
        match ty {
            ffi::LUA_TSTRING => {
                let mut len = 0;
                let s = ffi::lua_tolstring(state, -1, &mut len);
                encode_bytes(buf, std::slice::from_raw_parts(s.cast(), len));
            }
            ffi::LUA_TBOOLEAN => {
                buf.push(if ffi::lua_toboolean(state, -1) != 0 {
                    0xc3
                } else {
                    0xc2
                });
            }
            ffi::LUA_TNUMBER => encode_number(buf, ffi::lua_tonumber(state, -1)),
            ffi::LUA_TTABLE => {
                if table_is_an_array(state)? {
                    encode_array(state, buf, level)?;
                } else {
                    encode_map(state, buf, level)?;
                }
            }
            // Functions, userdata and threads have no MessagePack form
            _ => buf.push(0xc0),
        }
        ffi::lua_pop(state, 1);
    }
    Ok(())
}

/// True if the table on top of the stack has exactly the keys 1..n.
unsafe fn table_is_an_array(state: *mut lua_State) -> Result<bool, Fail> {
    unsafe {
        let top = ffi::lua_gettop(state);
        check_stack(state, 2, c"stack overflow (in function table_is_an_array)")?;
        let (mut count, mut max) = (0, 0);
        ffi::lua_pushnil(state);
        while ffi::lua_next(state, -2) != 0 {
            ffi::lua_pop(state, 1);
            if ffi::lua_type(state, -1) != ffi::LUA_TNUMBER {
                ffi::lua_settop(state, top);
                return Ok(false);
            }
            let n = ffi::lua_tonumber(state, -1);
            // Redis tests the key against a C int
            if n <= 0.0 || n >= 2147483648.0 || n.trunc() != n {
                ffi::lua_settop(state, top);
                return Ok(false);
            }
            max = max.max(n as i32);
            count += 1;
        }
        // Keys are distinct and all in 1..=max, so as many keys as the largest
        // one means every key in between is there.
        Ok(max == count)
    }
}

unsafe fn encode_array(state: *mut lua_State, buf: &mut Vec<u8>, level: c_int) -> Result<(), Fail> {
    unsafe {
        let len = ffi::lua_objlen(state, -1);
        encode_len(buf, len, 0x90, 0xdc, 0xdd);
        check_stack(
            state,
            1,
            c"stack overflow (in function mp_encode_lua_table_as_array)",
        )?;
        for i in 1..=len {
            // Every index is present, so this sees what Redis's lua_gettable does
            ffi::lua_rawgeti(state, -1, i as lua_Integer);
            encode(state, buf, level + 1)?;
        }
    }
    Ok(())
}

unsafe fn encode_map(state: *mut lua_State, buf: &mut Vec<u8>, level: c_int) -> Result<(), Fail> {
    unsafe {
        check_stack(
            state,
            3,
            c"stack overflow (in function mp_encode_lua_table_as_map)",
        )?;
        let mut len = 0;
        ffi::lua_pushnil(state);
        while ffi::lua_next(state, -2) != 0 {
            ffi::lua_pop(state, 1);
            len += 1;
        }
        encode_len(buf, len, 0x80, 0xde, 0xdf);
        ffi::lua_pushnil(state);
        while ffi::lua_next(state, -2) != 0 {
            // Copy the key so it stays on the stack for lua_next
            ffi::lua_pushvalue(state, -2);
            encode(state, buf, level + 1)?;
            encode(state, buf, level + 1)?;
        }
    }
    Ok(())
}

/// An array or map header: the fix form, then 16 and 32 bits.
fn encode_len(buf: &mut Vec<u8>, len: usize, fix: u8, m16: u8, m32: u8) {
    if len <= 15 {
        buf.push(fix | len as u8);
    } else if len <= 0xffff {
        buf.push(m16);
        buf.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        buf.push(m32);
        buf.extend_from_slice(&(len as u32).to_be_bytes());
    }
}

fn encode_bytes(buf: &mut Vec<u8>, s: &[u8]) {
    let len = s.len();
    if len < 32 {
        buf.push(0xa0 | len as u8);
    } else if len <= 0xff {
        buf.extend_from_slice(&[0xd9, len as u8]);
    } else if len <= 0xffff {
        buf.push(0xda);
        buf.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        buf.push(0xdb);
        buf.extend_from_slice(&(len as u32).to_be_bytes());
    }
    buf.extend_from_slice(s);
}

fn encode_number(buf: &mut Vec<u8>, n: f64) {
    // Redis checks `(int64_t)n == n`. The cast is undefined out of range, and
    // this is what it comes to on x86-64. -0.0 passes and packs as 0.
    if (-9223372036854775808.0..9223372036854775808.0).contains(&n) && n.trunc() == n {
        encode_int(buf, n as i64);
    } else if f64::from(n as f32) == n {
        buf.push(0xca);
        buf.extend_from_slice(&(n as f32).to_be_bytes());
    } else {
        buf.push(0xcb);
        buf.extend_from_slice(&n.to_be_bytes());
    }
}

fn encode_int(buf: &mut Vec<u8>, n: i64) {
    if n >= 0 {
        if n <= 127 {
            buf.push(n as u8);
        } else if n <= 0xff {
            buf.extend_from_slice(&[0xcc, n as u8]);
        } else if n <= 0xffff {
            buf.push(0xcd);
            buf.extend_from_slice(&(n as u16).to_be_bytes());
        } else if n <= 0xffff_ffff {
            buf.push(0xce);
            buf.extend_from_slice(&(n as u32).to_be_bytes());
        } else {
            buf.push(0xcf);
            buf.extend_from_slice(&(n as u64).to_be_bytes());
        }
    } else if n >= -32 {
        buf.push(n as i8 as u8);
    } else if n >= -128 {
        buf.extend_from_slice(&[0xd0, n as i8 as u8]);
    } else if n >= -32768 {
        buf.push(0xd1);
        buf.extend_from_slice(&(n as i16).to_be_bytes());
    } else if n >= -2147483648 {
        buf.push(0xd2);
        buf.extend_from_slice(&(n as i32).to_be_bytes());
    } else {
        buf.push(0xd3);
        buf.extend_from_slice(&n.to_be_bytes());
    }
}

// ── Decoding ─────────────────────────────────────────────────────────

/// `cmsgpack.unpack(s)`: every object in `s`, one return value each.
unsafe extern "C-unwind" fn unpack(state: *mut lua_State) -> c_int {
    unsafe { unpack_checked(state, 0, 0) }
}

/// `cmsgpack.unpack_one(s [, offset])`: the offset after the first object
/// (-1 at the end of `s`), then that object.
unsafe extern "C-unwind" fn unpack_one(state: *mut lua_State) -> c_int {
    unsafe {
        let offset = ffi::luaL_optinteger(state, 2, 0);
        ffi::lua_pop(state, ffi::lua_gettop(state) - 1);
        unpack_checked(state, 1, offset)
    }
}

/// `cmsgpack.unpack_limit(s, limit [, offset])`: as `unpack_one`, for up to
/// `limit` objects.
unsafe extern "C-unwind" fn unpack_limit(state: *mut lua_State) -> c_int {
    unsafe {
        let limit = ffi::luaL_checkinteger(state, 2);
        let offset = ffi::luaL_optinteger(state, 3, 0);
        ffi::lua_pop(state, ffi::lua_gettop(state) - 1);
        unpack_checked(state, limit, offset)
    }
}

/// Check the input, offset and limit as Redis does, then decode.
unsafe fn unpack_checked(state: *mut lua_State, limit: lua_Integer, offset: lua_Integer) -> c_int {
    unsafe {
        let mut len = 0;
        ffi::luaL_checklstring(state, 1, &mut len);
        if offset < 0 || limit < 0 {
            // Redis reports the input's length where it says limit
            ffi::luaL_error(
                state,
                c"Invalid request to unpack with offset of %d and limit of %d.".as_ptr(),
                offset as c_int,
                len as c_int,
            );
        } else if offset as usize > len {
            ffi::luaL_error(
                state,
                c"Start offset %d greater than input length %d.".as_ptr(),
                offset as c_int,
                len as c_int,
            );
        }
        run_body(
            state,
            Scratch {
                limit,
                offset,
                ..Scratch::default()
            },
        )
    }
}

/// A limit and offset of 0 decode everything and return no offset, so
/// `unpack_limit(s, 0)` behaves as `unpack(s)`, as in Redis.
unsafe extern "C-unwind" fn unpack_body(state: *mut lua_State) -> c_int {
    unsafe {
        let scratch = scratch(state);
        let (limit, offset) = (scratch.limit, scratch.offset);
        // The entry point checked it and made it a string
        let mut len = 0;
        let s = ffi::lua_tolstring(state, 1, &mut len);
        let decode_all = limit == 0 && offset == 0;
        let limit = if decode_all {
            lua_Integer::from(c_int::MAX)
        } else {
            limit
        };

        // The string stays at stack index 1 for the whole call
        let input =
            std::slice::from_raw_parts(s.cast::<u8>().add(offset as usize), len - offset as usize);
        let mut cur = Cursor { rest: input };
        let mut count: c_int = 0;
        while !cur.rest.is_empty() && lua_Integer::from(count) < limit {
            if let Err(fail) = decode(state, &mut cur, &mut scratch.open) {
                raise(state, fail);
            }
            count += 1;
        }

        if !decode_all {
            if let Err(fail) = check_stack(state, 1, c"stack overflow (in function mp_unpack_full)")
            {
                raise(state, fail);
            }
            let next = if cur.rest.is_empty() {
                -1
            } else {
                (len - cur.rest.len()) as lua_Integer
            };
            ffi::lua_pushinteger(state, next);
            ffi::lua_insert(state, 2);
            count += 1;
        }
        count
    }
}

struct Cursor<'a> {
    rest: &'a [u8],
}

impl Cursor<'_> {
    fn need(&self, n: usize) -> Result<(), Fail> {
        if self.rest.len() < n {
            return Err(Fail::MissingBytes);
        }
        Ok(())
    }

    /// The `N` bytes after the marker, which has been checked for.
    fn after_marker<const N: usize>(&self) -> Result<[u8; N], Fail> {
        self.need(1 + N)?;
        Ok(self.rest[1..=N].try_into().unwrap())
    }

    fn consume(&mut self, n: usize) {
        self.rest = &self.rest[n..];
    }
}

/// An array or map being filled in, with its table on the stack.
enum Open {
    /// Its next index is on the stack above the table while an element is
    /// decoded.
    Array { left: usize, next_index: f64 },
    /// Its key is on the stack above the table while the value is decoded.
    Map { left: usize, have_key: bool },
}

/// Decode one object onto the stack.
///
/// Redis recurses into arrays and maps. This keeps the open ones on the heap
/// instead, but pushes onto the Lua stack exactly what each level of Redis's
/// recursion does, so the same depth runs out of stack slots.
unsafe fn decode(
    state: *mut lua_State,
    cur: &mut Cursor,
    open: &mut Vec<Open>,
) -> Result<(), Fail> {
    open.clear();
    loop {
        cur.need(1)?;
        unsafe {
            check_stack(
                state,
                1,
                c"stack overflow (too many return values at once; use unpack_one or unpack_limit instead.)",
            )?;
            let marker = cur.rest[0];
            let mut complete = true;
            match marker {
                0xcc => {
                    let [v] = cur.after_marker::<1>()?;
                    ffi::lua_pushinteger(state, lua_Integer::from(v));
                    cur.consume(2);
                }
                0xd0 => {
                    let [v] = cur.after_marker::<1>()?;
                    ffi::lua_pushinteger(state, lua_Integer::from(v as i8));
                    cur.consume(2);
                }
                0xcd => {
                    let v = u16::from_be_bytes(cur.after_marker()?);
                    ffi::lua_pushinteger(state, lua_Integer::from(v));
                    cur.consume(3);
                }
                0xd1 => {
                    let v = i16::from_be_bytes(cur.after_marker()?);
                    ffi::lua_pushinteger(state, lua_Integer::from(v));
                    cur.consume(3);
                }
                0xce => {
                    let v = u32::from_be_bytes(cur.after_marker()?);
                    ffi::lua_pushinteger(state, lua_Integer::from(v));
                    cur.consume(5);
                }
                0xd2 => {
                    let v = i32::from_be_bytes(cur.after_marker()?);
                    ffi::lua_pushinteger(state, lua_Integer::from(v));
                    cur.consume(5);
                }
                0xcf => {
                    // Redis pushes this as a signed integer, so past i64::MAX
                    // it wraps negative.
                    let v = u64::from_be_bytes(cur.after_marker()?);
                    ffi::lua_pushinteger(state, v as lua_Integer);
                    cur.consume(9);
                }
                0xd3 => {
                    let v = i64::from_be_bytes(cur.after_marker()?);
                    ffi::lua_pushnumber(state, v as f64);
                    cur.consume(9);
                }
                0xc0 => {
                    ffi::lua_pushnil(state);
                    cur.consume(1);
                }
                0xc3 | 0xc2 => {
                    ffi::lua_pushboolean(state, c_int::from(marker == 0xc3));
                    cur.consume(1);
                }
                0xca => {
                    let v = f32::from_be_bytes(cur.after_marker()?);
                    ffi::lua_pushnumber(state, f64::from(v));
                    cur.consume(5);
                }
                0xcb => {
                    let v = f64::from_be_bytes(cur.after_marker()?);
                    ffi::lua_pushnumber(state, v);
                    cur.consume(9);
                }
                0xd9 => {
                    let [n] = cur.after_marker::<1>()?;
                    push_str(state, cur, 2, usize::from(n))?;
                }
                0xda => {
                    let n = u16::from_be_bytes(cur.after_marker()?);
                    push_str(state, cur, 3, usize::from(n))?;
                }
                0xdb => {
                    let n = u32::from_be_bytes(cur.after_marker()?);
                    push_str(state, cur, 5, n as usize)?;
                }
                0xdc => {
                    let n = u16::from_be_bytes(cur.after_marker()?);
                    cur.consume(3);
                    open_array(state, open, usize::from(n))?;
                    complete = false;
                }
                0xdd => {
                    let n = u32::from_be_bytes(cur.after_marker()?);
                    cur.consume(5);
                    open_array(state, open, n as usize)?;
                    complete = false;
                }
                0xde => {
                    let n = u16::from_be_bytes(cur.after_marker()?);
                    cur.consume(3);
                    open_map(state, open, usize::from(n));
                    complete = false;
                }
                0xdf => {
                    let n = u32::from_be_bytes(cur.after_marker()?);
                    cur.consume(5);
                    open_map(state, open, n as usize);
                    complete = false;
                }
                0x00..=0x7f => {
                    ffi::lua_pushinteger(state, lua_Integer::from(marker));
                    cur.consume(1);
                }
                0xe0..=0xff => {
                    ffi::lua_pushinteger(state, lua_Integer::from(marker as i8));
                    cur.consume(1);
                }
                0xa0..=0xbf => push_str(state, cur, 1, usize::from(marker & 0x1f))?,
                0x90..=0x9f => {
                    cur.consume(1);
                    open_array(state, open, usize::from(marker & 0x0f))?;
                    complete = false;
                }
                0x80..=0x8f => {
                    cur.consume(1);
                    open_map(state, open, usize::from(marker & 0x0f));
                    complete = false;
                }
                // bin, ext and the unused marker, none of which lua-cmsgpack
                // 0.4.0 knows
                _ => return Err(Fail::BadFormat),
            }

            // Store what is complete in the container it belongs to, closing
            // containers that are full, until an element is next to decode.
            loop {
                match open.last_mut() {
                    None => return Ok(()),
                    Some(Open::Array { left, next_index }) => {
                        if complete {
                            ffi::lua_rawset(state, -3);
                        }
                        if *left == 0 {
                            open.pop();
                            complete = true;
                            continue;
                        }
                        *left -= 1;
                        ffi::lua_pushnumber(state, *next_index);
                        *next_index += 1.0;
                        break;
                    }
                    Some(Open::Map { left, have_key }) => {
                        if complete {
                            if !*have_key {
                                *have_key = true;
                                break;
                            }
                            match ffi::lua_type(state, -2) {
                                ffi::LUA_TNIL => return Err(Fail::NilIndex),
                                ffi::LUA_TNUMBER if ffi::lua_tonumber(state, -2).is_nan() => {
                                    return Err(Fail::NanIndex);
                                }
                                _ => {}
                            }
                            ffi::lua_rawset(state, -3);
                            *have_key = false;
                        }
                        if *left == 0 {
                            open.pop();
                            complete = true;
                            continue;
                        }
                        *left -= 1;
                        break;
                    }
                }
            }
        }
    }
}

/// Push the `len` bytes after a `header`-byte string header.
unsafe fn push_str(
    state: *mut lua_State,
    cur: &mut Cursor,
    header: usize,
    len: usize,
) -> Result<(), Fail> {
    cur.need(header + len)?;
    unsafe { ffi::lua_pushlstring(state, cur.rest[header..].as_ptr().cast(), len) };
    cur.consume(header + len);
    Ok(())
}

unsafe fn open_array(state: *mut lua_State, open: &mut Vec<Open>, len: usize) -> Result<(), Fail> {
    unsafe {
        ffi::lua_newtable(state);
        check_stack(
            state,
            1,
            c"stack overflow (in function mp_decode_to_lua_array)",
        )?;
    }
    open.push(Open::Array {
        left: len,
        next_index: 1.0,
    });
    Ok(())
}

unsafe fn open_map(state: *mut lua_State, open: &mut Vec<Open>, len: usize) {
    unsafe { ffi::lua_newtable(state) };
    open.push(Open::Map {
        left: len,
        have_key: false,
    });
}

#[cfg(test)]
mod tests {
    use mlua::prelude::*;

    /// A plain state with cmsgpack, which unlike the sandbox has newproxy.
    fn lua() -> Lua {
        let lua = Lua::new();
        super::install(&lua).unwrap();
        lua
    }

    /// Decoding this allocates a string and a table slot per element.
    const BIG_ARRAY: &str =
        "string.char(0xdd, 0, 0, 0xc3, 0x50) .. string.rep(string.char(0xa3) .. 'abc', 50000)";

    #[test]
    fn failing_finalizer_during_unpack_is_a_lua_error() {
        let lua = lua();
        let script = format!(
            "local s = {BIG_ARRAY} \
             collectgarbage('collect') \
             collectgarbage('setpause', 100) \
             collectgarbage('setstepmul', 1000) \
             for _ = 1, 200 do \
               local p = newproxy(true) \
               getmetatable(p).__gc = function() error('from __gc') end \
             end \
             local ok, err = pcall(cmsgpack.unpack, s) \
             return ok, tostring(err)"
        );
        let (ok, err): (bool, String) = lua.load(script).eval().unwrap();
        assert!(!ok);
        assert!(err.contains("from __gc"), "{err}");
        let n: i64 = lua
            .load("return cmsgpack.unpack(cmsgpack.pack(7))")
            .eval()
            .unwrap();
        assert_eq!(n, 7);
    }

    #[test]
    fn memory_limit_during_unpack_and_pack_is_a_lua_error() {
        let lua = lua();
        lua.load(format!(
            "big = {BIG_ARRAY} packable = {{}} for i = 1, 50000 do packable[i] = 'v' .. i end"
        ))
        .exec()
        .unwrap();
        lua.set_memory_limit(lua.used_memory() + 256 * 1024)
            .unwrap();
        for call in [
            "cmsgpack.unpack(big)",
            "cmsgpack.pack(packable, packable, packable)",
        ] {
            let script = format!(
                "local ok, err = pcall(function() return {call} end) return ok, tostring(err)"
            );
            let (ok, err): (bool, String) = lua.load(script).eval().unwrap();
            assert!(!ok, "{call} succeeded");
            assert!(err.contains("not enough memory"), "{call}: {err}");
        }
        lua.set_memory_limit(0).unwrap();
        let n: i64 = lua
            .load("return cmsgpack.unpack(cmsgpack.pack(7))")
            .eval()
            .unwrap();
        assert_eq!(n, 7);
    }
}
