package sdkcore

import "testing"

func TestServiceURL(t *testing.T) {
	if url, ok, err := ServiceURL("users"); err != nil || !ok || url != "http://users.internal:8080" {
		t.Errorf("ServiceURL(users) = %q, %v, %v", url, ok, err)
	}
	if url, ok, err := ServiceURL("billing"); err != nil || ok {
		t.Errorf("ServiceURL(billing) = %q, %v, %v; want no address", url, ok, err)
	}
}
