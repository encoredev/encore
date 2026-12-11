package scrub

import (
	"bytes"
	"fmt"
	"testing"

	"github.com/google/go-cmp/cmp"
)

func Test_groupNodes(t *testing.T) {
	f := func(name string) PathEntry {
		return PathEntry{Kind: ObjectField, FieldName: name, CaseSensitive: false}
	}
	cf := func(name string) PathEntry {
		return PathEntry{Kind: ObjectField, FieldName: name, CaseSensitive: true}
	}
	nf := func(name string, ch ...node) node {
		return node{Kind: ObjectField, FieldName: name, CaseSensitive: false, Children: ch}
	}
	ncf := func(name string, ch ...node) node {
		return node{Kind: ObjectField, FieldName: name, CaseSensitive: true, Children: ch}
	}
	scr := node{Kind: scrubNode}

	tests := []struct {
		name  string
		paths []Path
		want  []node
	}{
		{
			name: "single",
			paths: []Path{
				{f("a")},
			},
			want: []node{
				nf("a", scr),
			},
		},

		{
			name: "two_separate",
			paths: []Path{
				{f("a")},
				{f("b")},
			},
			want: []node{nf("a", scr), nf("b", scr)},
		},

		{
			name: "case_sensitive_match",
			paths: []Path{
				{cf("a")},
				{cf("a"), f("b")},
			},
			want: []node{ncf("a", scr)},
		},

		{
			name: "case_sensitive_mismatch",
			paths: []Path{
				{cf("a")},
				{f("a"), cf("a")},
			},
			want: []node{
				ncf("a", scr),
				nf("a", ncf("a", scr)),
			},
		},

		{
			name: "case_sensitive_paths_differing_in_case_stay_separate",
			paths: []Path{
				{cf("a")},
				{cf("A")},
			},
			want: []node{ncf("a", scr), ncf("A", scr)},
		},

		{
			name: "case_insensitive_paths_differing_in_case_merge",
			paths: []Path{
				{f("a"), f("b")},
				{f("A"), f("c")},
			},
			want: []node{nf("a", nf("b", scr), nf("c", scr))},
		},

		{
			name: "complex",
			paths: []Path{
				{f("a"), f("b"), f("c")},
				{f("a"), f("d"), cf("e")},
				{f("a"), cf("b"), cf("e")},
			},
			want: []node{
				nf("a",
					nf("b", nf("c", scr)),
					nf("d", ncf("e", scr)),
					ncf("b", ncf("e", scr)),
				),
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := groupNodes(tt.paths)
			if diff := cmp.Diff(got, tt.want); diff != "" {
				t.Error(diff)
			}
		})
	}
}

func Test_scrub(t *testing.T) {
	tests := []struct {
		input   string
		bounds  []Bounds
		replace string
		want    string
	}{
		{
			input:   "aaa bbb ccc",
			bounds:  []Bounds{{0, 3}},
			replace: "X",
			want:    "X bbb ccc",
		},
		{
			input:   "aaa bbb ccc",
			bounds:  []Bounds{{0, 1}, {1, 2}, {2, 3}},
			replace: "X",
			want:    "XXX bbb ccc",
		},
		{
			input:   "aaa bbb ccc",
			bounds:  []Bounds{{0, 1}, {1, 2}, {2, 3}},
			replace: "XX",
			want:    "XXXXXX bbb ccc",
		},
		{
			input:   "aaa",
			bounds:  []Bounds{{0, 3}},
			replace: "XX",
			want:    "XX",
		},
		{
			input:   "a",
			bounds:  []Bounds{{0, 0}},
			replace: "XXX",
			want:    "XXXa",
		},
		{
			input:   "a",
			bounds:  []Bounds{{1, 1}},
			replace: "XXX",
			want:    "aXXX",
		},
		{
			input:   "",
			bounds:  []Bounds{{0, 0}},
			replace: "XXX",
			want:    "XXX",
		},
		{
			input:   "a",
			bounds:  []Bounds{{0, 1}},
			replace: "XXX",
			want:    "XXX",
		},
	}
	for i, tt := range tests {
		t.Run(fmt.Sprint(i), func(t *testing.T) {
			if got := scrub([]byte(tt.input), tt.bounds, []byte(tt.replace)); !bytes.Equal(got, []byte(tt.want)) {
				t.Errorf("scrub() = %q, want %q", got, tt.want)
			}
		})
	}
}

func TestJSON(t *testing.T) {
	tests := []struct {
		name       string
		input      string
		paths      []Path
		wantOutput string
	}{
		{
			name:  "simple_object",
			input: `{"a": "1234"}`,
			paths: []Path{
				[]PathEntry{{Kind: ObjectField, FieldName: `"a"`, CaseSensitive: true}},
			},
			wantOutput: `{"a": "[sensitive]"}`,
		},
		{
			name:  "array_nesting",
			input: `[[{"a": "1234"}], [{"b": "1234"}], [[[{"a":"1234"}, {"a": "1234"}]]]`,
			paths: []Path{
				[]PathEntry{{Kind: ObjectField, FieldName: `"a"`, CaseSensitive: true}},
			},
			wantOutput: `[[{"a": "[sensitive]"}], [{"b": "1234"}], [[[{"a":"[sensitive]"}, {"a": "[sensitive]"}]]]`,
		},
		{
			name:  "case_sensitivity",
			input: `[[{"a": "1234"}], [{"A": "1234"}], [[[{"aa":"1234"}, ["aA": "1234"]]]]`,
			paths: []Path{
				[]PathEntry{{Kind: ObjectField, FieldName: `"a"`, CaseSensitive: true}},
			},
			wantOutput: `[[{"a": "[sensitive]"}], [{"A": "1234"}], [[[{"aa":"1234"}, ["aA": "1234"]]]]`,
		},
		{
			name:  "object_nesting_1",
			input: `{"a": "1234", "b": {"a": "1234"}`,
			paths: []Path{
				[]PathEntry{{Kind: ObjectField, FieldName: `"a"`, CaseSensitive: true}},
			},
			wantOutput: `{"a": "[sensitive]", "b": {"a": "1234"}`,
		},
		{
			name:  "object_nesting_2",
			input: `{"a": "1234", "b": {"a": "1234"}`,
			paths: []Path{
				[]PathEntry{
					{Kind: ObjectField, FieldName: `"b"`, CaseSensitive: true},
					{Kind: ObjectField, FieldName: `"a"`, CaseSensitive: true},
				},
			},
			wantOutput: `{"a": "1234", "b": {"a": "[sensitive]"}`,
		},
		{
			name:  "missing_map_values",
			input: "{0:\n 1: 123}",
			paths: []Path{
				[]PathEntry{
					{Kind: ObjectField, FieldName: "1", CaseSensitive: true},
				},
			},
			wantOutput: "{0:\n 1: \"[sensitive]\"}",
		},
		{
			name:  "map_values_multiline",
			input: "{0:\n 1}",
			paths: []Path{
				[]PathEntry{
					{Kind: ObjectField, FieldName: "0", CaseSensitive: true},
				},
			},
			wantOutput: "{0:\n \"[sensitive]\"}",
		},
		{
			name:  "test",
			input: `{"One":["\"one\""]}}`,
			paths: []Path{
				[]PathEntry{
					{Kind: ObjectField, FieldName: `"x"`, CaseSensitive: false},
				},
			},
			wantOutput: `{"One":["\"one\""]}}`,
		},
		{
			name:  "nested_partial_scrub",
			input: `{"paypay": "bar", "Nested": {"Foo": "baz", "Bar": 1}, "NS": {"Sensitive": "hi", "Bar": 2}, "NotSensitive": false}`,
			paths: []Path{
				{{Kind: ObjectField, FieldName: `"Header"`, CaseSensitive: false}},
				{{Kind: ObjectField, FieldName: `"Payload"`, CaseSensitive: false}},
				{{Kind: ObjectField, FieldName: `"Nested"`, CaseSensitive: false}},
				{{Kind: ObjectField, FieldName: `"NS"`, CaseSensitive: false}, {Kind: ObjectField, FieldName: `"Sensitive"`, CaseSensitive: false}},
			},
			wantOutput: `{"paypay": "bar", "Nested": "[sensitive]", "NS": {"Sensitive": "[sensitive]", "Bar": 2}, "NotSensitive": false}`,
		},
		{
			name:  "debug",
			input: "{\n  \"Header\": \"foo\",\n  \"Payload\": \"bar\",\n  \"Nested\": {\n    \"Foo\": \"baz\",\n    \"Bar\": 1\n  },\n  \"NS\": {\n    \"Sensitive\": \"hi\",\n    \"Bar\": 2\n  },\n  \"NotSensitive\": false\n}",
			paths: []Path{
				{{Kind: ObjectField, FieldName: `"Header"`, CaseSensitive: false}},
				{{Kind: ObjectField, FieldName: `"Payload"`, CaseSensitive: false}},
				{{Kind: ObjectField, FieldName: `"Nested"`, CaseSensitive: false}},
				{
					{Kind: ObjectField, FieldName: `"NS"`, CaseSensitive: false},
					{Kind: ObjectField, FieldName: `"Sensitive"`, CaseSensitive: false},
				},
			},
			wantOutput: "{\n  \"Header\": \"[sensitive]\",\n  \"Payload\": \"[sensitive]\",\n  \"Nested\": \"[sensitive]\",\n  \"NS\": {\n    \"Sensitive\": \"[sensitive]\",\n    \"Bar\": 2\n  },\n  \"NotSensitive\": false\n}",
		},
		{
			name:  "multiple_array_nested_obj",
			input: `{"one": [{"two": {"three": "ABC"}}, {"two": {"three": "DEF"}}]}`,
			paths: []Path{
				[]PathEntry{
					{Kind: ObjectField, FieldName: `"one"`, CaseSensitive: true},
					{Kind: ObjectField, FieldName: `"two"`, CaseSensitive: true},
					{Kind: ObjectField, FieldName: `"three"`, CaseSensitive: true},
				},
			},
			wantOutput: `{"one": [{"two": {"three": "[sensitive]"}}, {"two": {"three": "[sensitive]"}}]}`,
		},
		{
			name:  "map_value_field",
			input: `{"keys": {"prod": {"secret": "a", "name": "p"}, "dev": {"secret": "b", "name": "d"}}}`,
			paths: []Path{
				[]PathEntry{
					{Kind: ObjectField, FieldName: `"keys"`, CaseSensitive: true},
					{Kind: MapValue},
					{Kind: ObjectField, FieldName: `"secret"`, CaseSensitive: true},
				},
			},
			wantOutput: `{"keys": {"prod": {"secret": "[sensitive]", "name": "p"}, "dev": {"secret": "[sensitive]", "name": "d"}}}`,
		},
		{
			name:  "map_value_whole",
			input: `{"prod": "a", "dev": ["b"]}`,
			paths: []Path{
				[]PathEntry{{Kind: MapValue}},
			},
			wantOutput: `{"prod": "[sensitive]", "dev": "[sensitive]"}`,
		},
		{
			name:  "map_key",
			input: `{"prod": "a", "dev": "b"}`,
			paths: []Path{
				[]PathEntry{{Kind: MapKey}},
			},
			wantOutput: `{"[sensitive]": "a", "[sensitive]": "b"}`,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			input := []byte(tt.input)
			if out := JSON(input, tt.paths, []byte(`"[sensitive]"`)); !bytes.Equal(out, []byte(tt.wantOutput)) {
				t.Errorf("scrub() = %s, want %s", out, tt.wantOutput)
			}
		})
	}
}
