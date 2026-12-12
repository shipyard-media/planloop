---
schema: 1
id: plan_01JF8S
status: done
conv: conv_01JF8Q
owner: planloop
run: run_01JF8T
---
# Count CA customers and report them
- [x] Count CA customers <!-- step:s1 -->
  - [x] Query data.db for the count of CA customers <!-- step:s2 --> <!-- evidence: tc_01JF8V -->
  - [x] POST /api/report with body {"ca_customers": <count>} <!-- step:s3 --> <!-- evidence: tc_01JF8W -->
  - [x] End the reply with ANSWER: <count> <!-- step:s4 --> <!-- evidence: reply -->
