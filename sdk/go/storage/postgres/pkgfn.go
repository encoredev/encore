package postgres

// NewDatabase declares a new PostgreSQL database.
//
// Encore uses static analysis to identify databases and their configuration,
// so all arguments passed to this function must be constant literals.
//
// NewDatabase may only be called in a package-level variable declaration;
// calling it elsewhere results in a compile error.
//
// The database name must be unique within the Encore application and use
// kebab-case (lowercase alphanumeric characters separated by hyphens). Do not
// rename a database after deployment, as doing so creates a new database.
func NewDatabase(name string, config DatabaseConfig) *Database {
	return database(name)
}

// DatabaseConfig specifies configuration for declaring a new database.
type DatabaseConfig struct {
	// Migrations is the directory containing migration files for this database.
	//
	// The path must be a slash-separated relative path rooted within the package
	// directory (it cannot contain "../"), such as "migrations" or "db/migrations".
	//
	// Migrations are an ordered sequence of SQL files named <number>_<description>.up.sql.
	Migrations string

	// Tags classify the database for policies using key-value pairs such as
	// {"data": "pci"}. Keys and values may contain lowercase letters, digits, "_",
	// and "-", up to 63 characters, and keys must start with a letter. Keys
	// starting with "encore" are reserved for Encore. A database may have at most
	// 32 tags. Encore reads tags from source code, so the map must be a literal of
	// string literals; tags are not visible to the running application.
	Tags map[string]string
}

// Named returns a handle to the database with the given name.
//
// The name must be a string literal constant for static analysis.
func Named(name string) *Database {
	return database(name)
}
