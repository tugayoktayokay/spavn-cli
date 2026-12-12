package calc

import (
	"testing"
	"time"
)

// An integration-style test that takes longer than SPAVN's 60s auto-background threshold, so
// the suite run goes to the background and the agent must wait for it to finish.
func TestSlowIntegration(t *testing.T) {
	time.Sleep(75 * time.Second)
	if Clamp(42, 0, 10) != 10 {
		t.Fatal("Clamp(42,0,10) != 10")
	}
}
