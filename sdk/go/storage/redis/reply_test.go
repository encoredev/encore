package redis

import "testing"

// What a reply leaves out reads as a nil pointer, and what it holds as a
// pointer to it.
func TestMissingRepliesAreNil(t *testing.T) {
	b := func(s string) any { return []byte(s) }

	pos, err := Reply{v: []any{[]any{b("13.4"), b("52.5")}, nil}}.GeoPositions()
	if err != nil || len(pos) != 2 || pos[0] == nil || *pos[0] != (GeoPosition{Longitude: 13.4, Latitude: 52.5}) || pos[1] != nil {
		t.Errorf("GeoPositions = %v, %v", pos, err)
	}

	found, err := Reply{v: []any{
		b("plain"),
		[]any{b("all"), b("1.5"), int64(42), []any{b("1"), b("2")}},
	}}.GeoRadius()
	if err != nil || len(found) != 2 {
		t.Fatalf("GeoRadius = %v, %v", found, err)
	}
	if r := found[0]; r.Name != "plain" || r.Dist != nil || r.Hash != nil || r.Coord != nil {
		t.Errorf("a plain result = %+v", r)
	}
	r := found[1]
	if r.Name != "all" || r.Dist == nil || *r.Dist != 1.5 || r.Hash == nil || *r.Hash != 42 ||
		r.Coord == nil || *r.Coord != (GeoPosition{Longitude: 1, Latitude: 2}) {
		t.Errorf("a full result = %+v", r)
	}

	info, err := Reply{v: []any{
		b("length"), int64(1),
		b("first-entry"), []any{b("1-0"), []any{b("k"), b("v")}},
		b("last-entry"), nil,
	}}.StreamInfo()
	if err != nil || info.FirstEntry == nil || info.FirstEntry.ID != "1-0" || info.LastEntry != nil {
		t.Errorf("StreamInfo = %+v, %v", info, err)
	}
}
