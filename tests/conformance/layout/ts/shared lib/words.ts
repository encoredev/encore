// Code the app's services share, outside any service's directory, in a
// directory whose name has a space.

/** A greeting for `name`. */
export function greet(name: string): string {
  return `Hello, ${name}!`;
}
