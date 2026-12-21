// What a Go program needs of the kernel, for tests/golang.rs: signal stacks and handlers
// for its own faults (nil dereferences become panics), signals that interrupt busy loops
// (how the scheduler and the garbage collector stop goroutines), threads, futexes, epoll,
// timers and processes. Runs on Linux too.
package main

import (
	"crypto/sha256"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"runtime"
	"sync"
	"syscall"
	"time"
)

var failed bool

func check(ok bool, what string, detail ...any) {
	if ok {
		fmt.Println("ok  ", what)
	} else {
		fmt.Println("FAIL", what, detail)
		failed = true
	}
}

func caught(f func()) (err any) {
	defer func() { err = recover() }()
	f()
	return nil
}

type node struct {
	pad  [64]int
	next *node
}

//go:noinline
func deref(n *node) int { return n.pad[3] }

//go:noinline
func div(a, b int) int { return a / b }

var sink int

func main() {
	if len(os.Args) > 1 {
		fmt.Println("child of", os.Args[1])
		os.Exit(3)
	}

	check(caught(func() { sink = deref(nil) }) != nil, "a nil dereference is a panic")
	check(caught(func() { sink = div(1, sink-sink) }) != nil, "so is a division by zero")
	n := 0
	for i := 0; i < 1000; i++ {
		if caught(func() { sink = deref(nil) }) != nil {
			n++
		}
	}
	check(n == 1000, "a thousand times over", n)

	// One thread for Go code, and a goroutine that never yields.
	old := runtime.GOMAXPROCS(1)
	stop, spun := false, make(chan bool)
	go func() {
		for i := 0; !stop; i++ {
			sink = i
		}
		spun <- true
	}()
	start := time.Now()
	time.Sleep(20 * time.Millisecond)
	took := time.Since(start)
	stop = true
	check(took < 2*time.Second, "a busy goroutine is preempted", took)
	select {
	case <-spun:
	case <-time.After(5 * time.Second): // the compiler may have made it endless
	}
	runtime.GOMAXPROCS(old)

	// Garbage collection while goroutines compute, allocate and grow their stacks.
	var wg sync.WaitGroup
	var mu sync.Mutex
	sums := map[[32]byte]int{}
	for g := 0; g < 16; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			var list *node
			h := [32]byte{}
			for i := 0; i < 3000; i++ {
				list = &node{next: list}
				if i%500 == 0 {
					list = nil
				}
				h = sha256.Sum256(h[:])
			}
			var deep func(n int) int
			deep = func(n int) int {
				var b [128]byte
				b[n%128] = 1
				if n == 0 {
					return int(b[0])
				}
				return deep(n-1) + int(b[n%128])
			}
			mu.Lock()
			sums[h] += deep(20000)
			mu.Unlock()
		}()
	}
	for i := 0; i < 5; i++ {
		runtime.GC()
	}
	wg.Wait()
	check(len(sums) == 1, "16 goroutines agree")
	for _, v := range sums {
		check(v == 16*20001, "on 20000 frames of stack each", v)
	}
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	check(m.NumGC >= 5, "with garbage collections meanwhile", m.NumGC)

	ch := make(chan os.Signal, 1)
	signal.Notify(ch, syscall.SIGUSR1)
	syscall.Kill(os.Getpid(), syscall.SIGUSR1)
	select {
	case s := <-ch:
		check(s == syscall.SIGUSR1, "signal.Notify")
	case <-time.After(5 * time.Second):
		check(false, "signal.Notify")
	}

	l, err := net.Listen("tcp", "127.0.0.1:0")
	check(err == nil, "listen", err)
	if err == nil {
		go http.Serve(l, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { fmt.Fprint(w, "hello ", r.URL.Path) }))
		var ok int
		for i := 0; i < 20; i++ {
			wg.Add(1)
			go func(i int) {
				defer wg.Done()
				r, err := http.Get(fmt.Sprintf("http://%s/%d", l.Addr(), i))
				if err != nil {
					fmt.Println(err)
					return
				}
				b, _ := io.ReadAll(r.Body)
				r.Body.Close()
				mu.Lock()
				if string(b) == fmt.Sprintf("hello /%d", i) {
					ok++
				}
				mu.Unlock()
			}(i)
		}
		wg.Wait()
		check(ok == 20, "20 HTTP requests at once", ok)
	}

	out, err := exec.Command(os.Args[0], "gotest").CombinedOutput()
	e, isExit := err.(*exec.ExitError)
	check(isExit && e.ExitCode() == 3 && string(out) == "child of gotest\n", "a child process", err, string(out))

	if failed {
		os.Exit(1)
	}
	fmt.Println("gotest ok", runtime.Version())
}
