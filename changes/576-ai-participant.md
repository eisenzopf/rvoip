---
section: Changed
breaking: false
---
`Orchestrator::attach_ai` now joins the AI to the Connection's Session as its own
Participant, with kind `Ai` and role `Agent`. The Participant leaves the Session when
the attachment is detached or torn down. The Session's vCon therefore lists the
AI as a separate party. `Orchestrator::ai_attachment_participant` returns the
Participant id.
