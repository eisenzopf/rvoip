---
section: Added
breaking: false
---
`rvoip-redis` (with the new `moq-publication` feature) adds `RedisMoqPublicationAuthority`, a
Redis-backed `MoqPublisherPublicationAuthority` that lets one replica at a time
publish a stream. Replicas `claim`, `renew` and `release` a time-limited lease
keyed by certificate fingerprint and namespace; each claim gets a new,
increasing fence, so a replica that lost its lease is rejected on its next
admission revalidation.
