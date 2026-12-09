//! Code the app's services share, outside any service's directory, in a
//! directory whose name has a space.

/// A greeting for `name`.
pub fn greet(name: &str) -> String {
    format!("Hello, {name}!")
}
