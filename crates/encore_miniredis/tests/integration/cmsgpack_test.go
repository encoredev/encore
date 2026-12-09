package main

// cmsgpack in Lua scripts.

import (
	"fmt"
	"testing"
)

// cmsgpackPrelude defines what the scripts use to compare decoded values:
// dump renders any value with table keys sorted, so a comparison doesn't
// depend on iteration order, and try runs f under pcall and dumps every
// result or the error.
const cmsgpackPrelude = `
local function dump(v)
  local t = type(v)
  if t == 'table' then
    local keys = {}
    for k in pairs(v) do keys[#keys+1] = k end
    table.sort(keys, function(a, b)
      local ta, tb = type(a), type(b)
      if ta ~= tb then return ta < tb end
      if ta == 'number' or ta == 'string' then return a < b end
      return tostring(a) < tostring(b)
    end)
    local parts = {}
    for _, k in ipairs(keys) do parts[#parts+1] = dump(k) .. '=' .. dump(v[k]) end
    return '{' .. table.concat(parts, ',') .. '}'
  elseif t == 'number' then
    return 'n:' .. string.format('%.17g', v)
  elseif t == 'string' then
    return 's:' .. string.format('%q', v)
  else
    return t .. ':' .. tostring(v)
  end
end
local function try(f, ...)
  local r = {pcall(f, ...)}
  if not r[1] then return 'ERR ' .. tostring(r[2]) end
  local parts = {}
  for i = 2, table.maxn(r) do parts[#parts+1] = dump(r[i]) end
  return (table.maxn(r) - 1) .. ':' .. table.concat(parts, ' ')
end
`

func TestCmsgpack(t *testing.T) {
	skip(t)

	type tc struct {
		name, script string
		args         []string
	}
	// pack returns the packed bytes as they are
	pack := func(name, expr string) tc {
		return tc{name: "pack " + name, script: "return cmsgpack.pack(" + expr + ")"}
	}
	// packErr is pack, with an error returned as its message
	packErr := func(name, expr string) tc {
		return tc{name: "pack " + name, script: "local ok, r = pcall(cmsgpack.pack, " + expr + ") if ok then return r end return 'ERR ' .. tostring(r)"}
	}
	// unpack decodes bytes built in Lua
	unpack := func(name, raw string) tc {
		return tc{name: "unpack " + name, script: "return try(cmsgpack.unpack, " + raw + ")"}
	}
	script := func(name, script string, args ...string) tc {
		return tc{name: name, script: script, args: args}
	}
	nested := func(depth int) string {
		return fmt.Sprintf("(function() local t = {} local cur = t for _ = 1, %d do cur[1] = {} cur = cur[1] end return t end)()", depth)
	}

	cases := []tc{
		pack("nil", "nil"), pack("true", "true"), pack("false", "false"),
		pack("0", "0"), pack("127", "127"), pack("128", "128"), pack("255", "255"), pack("256", "256"),
		pack("65535", "65535"), pack("65536", "65536"), pack("2^32-1", "4294967295"), pack("2^32", "4294967296"),
		pack("2^53", "2^53"), pack("2^63", "2^63"), pack("2^64", "2^64"), pack("2^31", "2^31"),
		pack("-1", "-1"), pack("-32", "-32"), pack("-33", "-33"), pack("-128", "-128"), pack("-129", "-129"),
		pack("-32768", "-32768"), pack("-32769", "-32769"), pack("-2^31", "-2^31"), pack("-2^31-1", "-2^31-1"),
		pack("-2^53", "-2^53"), pack("-2^63", "-2^63"), pack("-2^63-2048", "-2^63 - 2048"),
		pack("0.5", "0.5"), pack("3.5", "3.5"), pack("0.1", "0.1"), pack("1/3", "1/3"),
		pack("1e300", "1e300"), pack("1e-300", "1e-300"), pack("denormal", "4.9e-324"),
		pack("16777216.5", "16777216.5"), pack("inf", "1/0"), pack("-inf", "-1/0"), pack("nan", "0/0"),
		pack("-0.0", "-0.0"), pack("3.0", "3.0"),
		pack("empty string", "''"), pack("str31", "string.rep('a', 31)"), pack("str32", "string.rep('a', 32)"),
		pack("str255", "string.rep('a', 255)"), pack("str256", "string.rep('a', 256)"),
		pack("str65535", "string.rep('a', 65535)"), pack("str65536", "string.rep('a', 65536)"),
		pack("binary string", "string.char(0, 255, 128, 10, 13)"), pack("numeric string", "'123'"),

		pack("{}", "{}"), pack("{1,2,3}", "{1,2,3}"),
		pack("array 15", "{1,2,3,4,5,6,7,8,9,10,11,12,13,14,15}"),
		pack("array 16", "{1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16}"),
		pack("array 65536", "(function() local t = {} for i = 1, 65536 do t[i] = i end return t end)()"),
		pack("array of 20000 strings", "(function() local t = {} for i = 1, 20000 do t[i] = 'v' .. i end return t end)()"),
		pack("{a=1}", "{a=1}"),
		pack("map 16 keys", "(function() local t = {} for i = 1, 16 do t['k'..i] = i end return t end)()"),
		pack("map 65536 keys", "(function() local t = {} for i = 1, 65536 do t['k'..i] = i end return t end)()"),
		pack("map key order", "{alpha=1, beta=2, gamma=3, delta=4, name='job', data='x', opts={attempts=3, delay=0}, timestamp=1700000000000}"),
		pack("mixed array and named", "{'a', 'b', foo='kept'}"),
		pack("nested mixed", "{1, {a = {2, {b = 'c'}}, [10] = true}, 'z'}"),
		pack("{[2]=1}", "{[2]=1}"), pack("{[0]=1}", "{[0]=1}"), pack("{[-1]=1}", "{[-1]=1}"),
		pack("{[1.5]=1}", "{[1.5]=1}"), pack("{1,nil,3}", "{1,nil,3}"), pack("{[true]=1}", "{[true]=1}"),
		pack("sparse", "(function() local t = {} t[1] = 1 t[3] = 3 return t end)()"),
		pack("array with nil'd tail", "(function() local t = {1,2,3,4} t[4] = nil return t end)()"),
		pack("array with nil'd middle", "(function() local t = {1,2,3,4} t[2] = nil return t end)()"),
		pack("float keys", "{[1.0]='a', [2.0]='b'}"), pack("2^31 key", "{[2^31]='x'}"),
		pack("numeric-looking string keys", "{['1'] = 'a', ['2'] = 'b'}"),
		pack("metatable __index", "setmetatable({1, 2}, {__index = function() return 'x' end})"),
		pack("nested 15", nested(15)), pack("nested 16", nested(16)), pack("nested 17", nested(17)), pack("nested 20", nested(20)),
		pack("nested map 17", "(function() local t = {} local cur = t for _ = 1, 17 do cur.x = {} cur = cur.x end return t end)()"),
		pack("scalar at depth 16", "(function() local t = {} local cur = t for _ = 1, 15 do cur[1] = {} cur = cur[1] end cur[1] = 7 return t end)()"),
		pack("scalar at depth 17", "(function() local t = {} local cur = t for _ = 1, 16 do cur[1] = {} cur = cur[1] end cur[1] = 7 return t end)()"),
		pack("circular", "(function() local t = {} t[1] = t return t end)()"),
		pack("several args", "1, 'a', {}, nil, true"),
		packErr("function", "function() end"),
		packErr("table with function", "{function() end}"),
		packErr("table with function value", "{f=function() end}"),
		script("pack no args", "local ok, err = pcall(cmsgpack.pack) return tostring(err)"),
		script("pack 3990 args", "local t = {} for i = 1, 3990 do t[i] = i end local ok, r = pcall(cmsgpack.pack, unpack(t)) return ok and #r or tostring(r)"),
		script("pack 3999 tables", "local t = {} for i = 1, 3999 do t[i] = {} end local ok, r = pcall(cmsgpack.pack, unpack(t)) return ok and #r or tostring(r)"),
		script("pack 4001 args", "local t = {} for i = 1, 4001 do t[i] = i end local ok, r = pcall(cmsgpack.pack, unpack(t)) return ok and #r or tostring(r)"),

		unpack("nil", "string.char(0xc0)"), unpack("true", "string.char(0xc3)"), unpack("false", "string.char(0xc2)"),
		unpack("fixpos", "string.char(0x7f)"), unpack("fixneg", "string.char(0xe0)"),
		unpack("uint8", "string.char(0xcc, 0xff)"), unpack("uint16", "string.char(0xcd, 0xff, 0xff)"),
		unpack("uint32", "string.char(0xce, 0xff, 0xff, 0xff, 0xff)"),
		unpack("uint64 max", "string.char(0xcf, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff)"),
		unpack("uint64 2^63", "string.char(0xcf, 0x80, 0, 0, 0, 0, 0, 0, 0)"),
		unpack("uint64 2^53+1", "string.char(0xcf, 0, 0x20, 0, 0, 0, 0, 0, 1)"),
		unpack("int8", "string.char(0xd0, 0x80)"), unpack("int16", "string.char(0xd1, 0x80, 0x00)"),
		unpack("int32", "string.char(0xd2, 0x80, 0, 0, 0)"),
		unpack("int64 min", "string.char(0xd3, 0x80, 0, 0, 0, 0, 0, 0, 0)"),
		unpack("int64 -2^53-1", "string.char(0xd3, 0xff, 0xdf, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff)"),
		unpack("float32 0.1", "string.char(0xca, 0x3d, 0xcc, 0xcc, 0xcd)"),
		unpack("float64 0.1", "string.char(0xcb, 0x3f, 0xb9, 0x99, 0x99, 0x99, 0x99, 0x99, 0x9a)"),
		unpack("fixstr", "string.char(0xa3) .. 'abc'"), unpack("str8", "string.char(0xd9, 3) .. 'abc'"),
		unpack("str16", "string.char(0xda, 0, 3) .. 'abc'"), unpack("str32", "string.char(0xdb, 0, 0, 0, 3) .. 'abc'"),
		unpack("bin8", "string.char(0xc4, 3) .. 'abc'"), unpack("bin16", "string.char(0xc5, 0, 3) .. 'abc'"),
		unpack("bin32", "string.char(0xc6, 0, 0, 0, 3) .. 'abc'"),
		unpack("fixext1", "string.char(0xd4, 1, 0)"), unpack("ext8", "string.char(0xc7, 1, 1, 0)"),
		unpack("timestamp ext", "string.char(0xd6, 0xff, 0, 0, 0, 1)"),
		unpack("unused marker 0xc1", "string.char(0xc1)"),
		unpack("fixarray", "string.char(0x93, 1, 2, 3)"), unpack("array16", "string.char(0xdc, 0, 2, 1, 2)"),
		unpack("array32", "string.char(0xdd, 0, 0, 0, 2, 1, 2)"),
		unpack("array with nil", "string.char(0x93, 1, 0xc0, 3)"),
		unpack("fixmap", "string.char(0x82, 0xa1) .. 'a' .. string.char(1, 0xa1) .. 'b' .. string.char(2)"),
		unpack("map16", "string.char(0xde, 0, 1, 0xa1) .. 'a' .. string.char(1)"),
		unpack("map32", "string.char(0xdf, 0, 0, 0, 1, 0xa1) .. 'a' .. string.char(1)"),
		unpack("map nil key", "string.char(0x81, 0xc0, 1)"),
		unpack("map nan key", "string.char(0x81, 0xcb, 0x7f, 0xf8, 0, 0, 0, 0, 0, 0, 1)"),
		unpack("map nil value", "string.char(0x81, 0xa1) .. 'a' .. string.char(0xc0)"),
		unpack("map table key", "string.char(0x81, 0x90, 1)"),
		unpack("map duplicate key", "string.char(0x82, 0xa1) .. 'a' .. string.char(1, 0xa1) .. 'a' .. string.char(2)"),
		unpack("several objects", "string.char(1, 2, 3)"), unpack("empty", "''"),
		unpack("truncated uint16", "string.char(0xcd, 0xff)"), unpack("truncated str", "string.char(0xa5) .. 'ab'"),
		unpack("truncated array", "string.char(0x93, 1)"),
		unpack("truncated str32", "string.char(0xdb, 0, 0, 0, 9) .. 'abc'"),
		unpack("trailing garbage", "string.char(1, 0xc1)"), unpack("valid then truncated", "string.char(1, 0xcd)"),
		unpack("number arg", "5"), unpack("float arg", "3.5"),
		script("unpack nil arg", "return try(cmsgpack.unpack, nil)"),
		script("unpack no args", "return try(cmsgpack.unpack)"),
		script("unpack table arg", "return try(cmsgpack.unpack, {})"),
		script("unpack extra args", "return try(cmsgpack.unpack, string.char(1), 'x')"),
		script("unpack returned to client", "return cmsgpack.unpack(string.char(0x93, 1, 0xa1, 0x78, 3))"),

		unpack("nested 64", "string.rep(string.char(0x91), 64) .. string.char(0xc0)"),
		unpack("nested 500", "string.rep(string.char(0x91), 500) .. string.char(0xc0)"),
		unpack("nested 3999", "string.rep(string.char(0x91), 3999) .. string.char(0xc0)"),
		unpack("nested 4000", "string.rep(string.char(0x91), 4000) .. string.char(0xc0)"),
		unpack("nested 100000", "string.rep(string.char(0x91), 100000) .. string.char(0xc0)"),
		unpack("nested map values 3999", "string.rep(string.char(0x81, 0x01), 3999) .. string.char(0xc0)"),
		unpack("nested map values 4000", "string.rep(string.char(0x81, 0x01), 4000) .. string.char(0xc0)"),
		unpack("nested map keys 7990", "string.rep(string.char(0x81), 7990) .. string.char(0x01) .. string.rep(string.char(0x01), 7990)"),
		unpack("nested map keys 8000", "string.rep(string.char(0x81), 8000) .. string.char(0x01) .. string.rep(string.char(0x01), 8000)"),
		unpack("nested string keys 5000", "string.rep(string.char(0x81, 0xa1, 0x6b), 5000) .. string.char(0xc0)"),
		script("8000 objects", "local ok, err = pcall(cmsgpack.unpack, string.rep(string.char(1), 8000)) return ok and 'ok' or tostring(err)"),
		script("7999 objects and an extra arg", "local ok, err = pcall(cmsgpack.unpack, string.rep(string.char(1), 7999), 'x') return ok and 'ok' or tostring(err)"),

		script("unpack_one", "return try(cmsgpack.unpack_one, string.char(1, 2, 3))"),
		script("unpack_one offset", "return try(cmsgpack.unpack_one, string.char(1, 2, 3), 1)"),
		script("unpack_one last", "return try(cmsgpack.unpack_one, string.char(1, 2, 3), 2)"),
		script("unpack_one at end", "return try(cmsgpack.unpack_one, string.char(1, 2, 3), 3)"),
		script("unpack_one past end", "return try(cmsgpack.unpack_one, string.char(1, 2, 3), 4)"),
		script("unpack_one negative offset", "return try(cmsgpack.unpack_one, string.char(1, 2, 3), -1)"),
		script("unpack_one float offset", "return try(cmsgpack.unpack_one, string.char(1, 2, 3), 1.7)"),
		script("unpack_one string offset", "return try(cmsgpack.unpack_one, string.char(1, 2, 3), 'x')"),
		script("unpack_one empty", "return try(cmsgpack.unpack_one, '')"),
		script("unpack_limit", "return try(cmsgpack.unpack_limit, string.char(1, 2, 3), 2)"),
		script("unpack_limit 0", "return try(cmsgpack.unpack_limit, string.char(1, 2, 3), 0)"),
		script("unpack_limit 0 offset 1", "return try(cmsgpack.unpack_limit, string.char(1, 2, 3), 0, 1)"),
		script("unpack_limit past end", "return try(cmsgpack.unpack_limit, string.char(1, 2, 3), 10)"),
		script("unpack_limit negative", "return try(cmsgpack.unpack_limit, string.char(1, 2, 3), -2)"),
		script("unpack_limit no limit", "return try(cmsgpack.unpack_limit, string.char(1, 2, 3))"),
		script("unpack_limit truncated", "return try(cmsgpack.unpack_limit, string.char(1, 0xcd), 2)"),

		script("roundtrip nested", "return try(function() return cmsgpack.unpack(cmsgpack.pack({1, 'two', {three = 3, four = {4.5, true, false}}, -5})) end)"),
		script("roundtrip 2^53+1", "return try(function() return cmsgpack.unpack(cmsgpack.pack(2^53 + 1)) end)"),
		script("roundtrip map 65536", "local t = {} for i = 1, 65536 do t['k'..i] = i end return cmsgpack.unpack(cmsgpack.pack(t)).k65536"),
		script("module keys", "local k = {} for name in pairs(cmsgpack) do k[#k+1] = name end table.sort(k) return table.concat(k, ',')"),
		script("module metadata", "return {cmsgpack._NAME, cmsgpack._VERSION, cmsgpack._COPYRIGHT, cmsgpack._DESCRIPTION}"),

		// What a client sends in ARGV, as msgpackr encodes it
		script("ARGV msgpack", "return try(cmsgpack.unpack, ARGV[1])", "\x93\xa3job\xcd\x03\xe8\xc0"),
		script("ARGV msgpack with bin", "return try(cmsgpack.unpack, ARGV[1])", "\x92\xa1a\xc4\x02\x00\xff"),
	}

	real, mini := pair(t, "")
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			c := newClient(t, real, mini)
			c.Do("EVAL", append([]string{cmsgpackPrelude + tc.script, "0"}, tc.args...)...)
		})
	}
}
