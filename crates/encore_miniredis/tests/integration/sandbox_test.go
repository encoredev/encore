package main

// The globals a script can reach.

import "testing"

func TestScriptSandbox(t *testing.T) {
	skip(t)
	testRaw(t, func(c *client) {
		for _, name := range []string{
			"newproxy",
			"io",
			"require",
			"module",
			"package",
			"getfenv",
			"setfenv",
			"print",
			"loadfile",
			"dofile",
			"debug",
		} {
			c.Error("nonexistent global variable '"+name+"'", "EVAL", "return "+name, "0")
			// rawget skips the guard on _G, so this checks the value is gone
			// and not only hidden.
			c.Do("EVAL", "return type(rawget(_G, '"+name+"'))", "0")
		}
		c.Do("EVAL", "local out = {} for k in pairs(os) do out[#out+1] = k end return out", "0")
	})
}
