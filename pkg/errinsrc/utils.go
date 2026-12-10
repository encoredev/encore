package errinsrc

type ErrorList interface {
	Error() string
	ErrorList() []*ErrInSrc
}
