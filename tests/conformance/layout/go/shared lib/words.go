// Package words is code the app's services share: a module of the app's own,
// which the app's go.mod replaces with its directory.
package words

// Greet greets name.
func Greet(name string) string {
	return "Hello, " + name + "!"
}
