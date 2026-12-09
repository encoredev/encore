package secrets

var singleton = NewManager()

// Get resolves the secret key given to the service this process hosts. ok is
// false, with no error, when the service is given no value of it and the app
// runs locally.
func Get(key string) (val string, ok bool, err error) {
	return singleton.Get(key)
}

func Load(key string, inService string) string {
	return singleton.Load(key, inService)
}
