package encorechromedp

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// A statement names its step as it is written: on one line, without what
// stands around the call, and in short.
func TestAStatementIsNamedAsItIsWritten(t *testing.T) {
	src := "package shop\n" + // line 1
		"\n" +
		"func TestPay(t *testing.T) {\n" +
		"\terr := encorechromedp.Do(browser, chromedp.Click(`#pay`))\n" + // 4
		"\tif err := encorechromedp.Do(browser, chromedp.Click(\"#pay\")); err != nil {\n" + // 5
		"\t\tt.Fatal(err)\n" +
		"\t}\n" +
		"\terr = encorechromedp.Do(browser,\n" + // 8
		"\t\t// Open the shop.\n" +
		"\t\tchromedp.Navigate(url),\n" +
		"\t\tchromedp.Click(`button[name=\"pay\"]`),\n" +
		"\t)\n" +
		"\ttotal, err := encorechromedp.Run(browser, chromedp.Text(`#total (incl. tax`))\n" + // 13
		"\terr = encorechromedp.Do(browser,\n" + // 14
		strings.Repeat("\t\tchromedp.WaitVisible(`#a-rather-long-selector`),\n", 6) +
		"\t)\n" +
		"}\n"
	file := filepath.Join(t.TempDir(), "shop_test.go")
	if err := os.WriteFile(file, []byte(src), 0o644); err != nil {
		t.Fatal(err)
	}
	for line, want := range map[int]string{
		4:  "encorechromedp.Do(browser, chromedp.Click(`#pay`))",
		5:  `encorechromedp.Do(browser, chromedp.Click("#pay"))`,
		8:  "encorechromedp.Do(browser, chromedp.Navigate(url), chromedp.Click(`button[name=\"pay\"]`))",
		13: "encorechromedp.Run(browser, chromedp.Text(`#total (incl. tax`))",
	} {
		if got := statement(file, line); got != want {
			t.Errorf("line %d is named\n  %s\nwant\n  %s", line, got, want)
		}
	}
	long := statement(file, 14)
	if !strings.HasPrefix(long, "encorechromedp.Do(browser, chromedp.WaitVisible(") || !strings.HasSuffix(long, "…") {
		t.Errorf("a long statement is named %q", long)
	}
	if n := len([]rune(long)); n > maxStatementLen {
		t.Errorf("a long statement's name is %d characters, more than %d", n, maxStatementLen)
	}

	// Where there is nothing to read, there is no name.
	if got := statement(file, 99); got != "" {
		t.Errorf("a line past the file's end is named %q", got)
	}
	if got := statement(filepath.Join(t.TempDir(), "gone_test.go"), 1); got != "" {
		t.Errorf("a line of a file that is not there is named %q", got)
	}
}

// Brackets inside a string are no call's.
func TestBracketsInStringsAreNotCounted(t *testing.T) {
	for text, want := range map[string]int{
		"encorechromedp.Do(browser,":      1,
		"chromedp.Click(`a(b`),":          0,
		`chromedp.Click("a\")(("),`:       0,
		")":                               -1,
		"chromedp.Evaluate[int](`f((1)`)": 0,
	} {
		if got := brackets(text); got != want {
			t.Errorf("%s opens %d more than it closes, want %d", text, got, want)
		}
	}
}
