// This test is overlaid into the pinned upstream leakybucket package for
// qualification. It feeds parsed events to the original TimeMachine engine.
package leakybucket

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"

	"github.com/crowdsecurity/crowdsec/pkg/csconfig"
	"github.com/crowdsecurity/crowdsec/pkg/cwhub"
	"github.com/crowdsecurity/crowdsec/pkg/exprhelpers"
	"github.com/crowdsecurity/crowdsec/pkg/pipeline"
	"github.com/stretchr/testify/require"
)

const fixtureSource = "192.0.2.10"

type sipPolicyEvent struct {
	AtMS    int64  `json:"at_ms"`
	Target  string `json:"target"`
	Outcome string `json:"outcome"`
}

type sipPolicyAlert struct {
	RuleID string `json:"rule_id"`
	AtMS   int64  `json:"at_ms"`
}

func TestRvoipPinnedAsteriskTimelines(t *testing.T) {
	var fixture struct {
		Cases []struct {
			Name           string           `json:"name"`
			Events         []sipPolicyEvent `json:"events"`
			UpstreamAlerts []sipPolicyAlert `json:"upstream_alerts"`
		} `json:"cases"`
	}

	input, err := os.ReadFile(os.Getenv("RVOIP_CROWDSEC_TIMELINE"))
	require.NoError(t, err)
	require.NoError(t, json.Unmarshal(input, &fixture))
	require.NotEmpty(t, fixture.Cases)
	require.NoError(t, exprhelpers.Init(nil))

	hub, err := cwhub.NewHub(&csconfig.LocalHubCfg{
		HubDir:         "testdata/hub",
		HubIndexFile:   "testdata/hub/index.json",
		InstallDataDir: "testdata",
	}, nil)
	require.NoError(t, err)
	require.NoError(t, hub.Load())

	scenarioDir := os.Getenv("RVOIP_CROWDSEC_SCENARIOS")
	var inputs []*cwhub.Item
	for _, file := range []string{"asterisk_bf.yaml", "asterisk_user_enum.yaml"} {
		inputs = append(inputs, &cwhub.Item{
			Name: file,
			State: cwhub.ItemState{
				LocalPath: filepath.Join(scenarioDir, file),
			},
		})
	}

	for _, timeline := range fixture.Cases {
		t.Run(timeline.Name, func(t *testing.T) {
			factories, results, err := LoadBuckets(&csconfig.CrowdsecServiceCfg{}, hub, inputs, true)
			require.NoError(t, err)
			require.Len(t, factories, 2)
			actual := collectSipPolicyAlerts(t, factories, results, timeline.Events)
			require.Truef(t, slices.Equal(actual, timeline.UpstreamAlerts), "actual %+v expected %+v", actual, timeline.UpstreamAlerts)
			t.Logf("alerts: %+v", actual)
		})
	}
}

func collectSipPolicyAlerts(t *testing.T, factories []BucketFactory, results chan pipeline.Event, inputs []sipPolicyEvent) []sipPolicyAlert {
	t.Helper()
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()

	start := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	buckets := NewBucketStore()
	var alerts []sipPolicyAlert
	rules := map[string]string{
		"crowdsecurity/asterisk_bf":        "crowdsec-asterisk-failed-auth-volume",
		"crowdsecurity/asterisk_user_enum": "crowdsec-asterisk-distinct-targets",
	}
	for _, input := range inputs {
		timestamp := start.Add(time.Duration(input.AtMS) * time.Millisecond)
		event := pipeline.MakeEvent(true, pipeline.LOG, true)
		event.Time = timestamp
		event.MarshaledTime = timestamp.Format(time.RFC3339Nano)
		event.Meta["source_ip"] = fixtureSource
		event.Meta["target_user"] = input.Target
		if input.Outcome == "initial_challenge" {
			event.Meta["log_type"] = "fixture_digest_challenge"
		} else {
			event.Meta["log_type"] = "asterisk_failed_auth"
		}

		for index := range factories {
			factory := &factories[index]
			poured, err := PourItemToHolders(ctx, event, factories[index:index+1], buckets, nil)
			require.NoError(t, err)
			if !poured {
				continue
			}
			key := factory.BucketKey(fixtureSource)
			bucket, found := buckets.Load(key)
			require.True(t, found)
			// The order gate has observed completion of this pour. Read the
			// resulting overflow before supplying another event to this factory.
			if bucket.pendingOverflow == nil {
				continue
			}

			select {
			case result := <-results:
				if result.Overflow.Alert != nil {
					ruleID, found := rules[*result.Overflow.Alert.Scenario]
					require.True(t, found)
					observed, err := time.Parse(time.RFC3339Nano, result.MarshaledTime)
					require.NoError(t, err)
					alerts = append(alerts, sipPolicyAlert{RuleID: ruleID, AtMS: observed.Sub(start).Milliseconds()})
				}
			case <-time.After(5 * time.Second):
				t.Fatal("expected TimeMachine overflow")
			}
			buckets.Delete(key)
		}
	}

	active := len(buckets.Snapshot())
	cancel()
	for range active {
		select {
		case <-results:
		case <-time.After(5 * time.Second):
			t.Fatal("expected TimeMachine bucket shutdown")
		}
	}
	return alerts
}
