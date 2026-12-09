package objects

// NewBucket declares a new object storage bucket.
//
// See https://encore.dev/docs/primitives/object-storage for more information.
func NewBucket(name string, cfg BucketConfig) *Bucket {
	return newBucket(name)
}

// Named returns a handle to an existing object storage bucket with the given name.
//
// The name must be a string literal constant for static analysis.
func Named(name string) *Bucket {
	return newBucket(name)
}
