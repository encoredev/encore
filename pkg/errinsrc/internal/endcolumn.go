package internal

// GuessEndColumn guesses where the expression starting at offset ends.
func GuessEndColumn(data []byte, offset int) int {
	var params, brackets, braces int
	inBackticks := false

	for i := offset; i < len(data); i++ {
		switch data[i] {
		case '(':
			params++
		case '[':
			brackets++
		case '{':
			braces++
		case ')':
			params--
			if params <= 0 {
				return i + 1
			}
		case ']':
			brackets--
			if brackets <= 0 {
				return i + 1
			}
		case '}':
			braces--
			if braces <= 0 {
				return i + 1
			}
		case '`':
			inBackticks = !inBackticks
		case ';', ',', ':', '"', '\'':
			if !inBackticks && params == 0 && brackets == 0 && braces == 0 {
				return i + 1
			}
		case ' ', '\t', '\n', '\r':
			if params == 0 && brackets == 0 && braces == 0 {
				return i + 1
			}
		}
	}

	return len(data) + 1
}
