---
section: Fixed
breaking: true
---
Reading a numeric parameter of an address (`expires`, `received`, `ttl`, `q`,
`duration`, `rport`) or the `ptime` of an SDP media section no longer keeps
memory for the life of the process. `Address::get_param`,
`ReferredBy::get_param`, `ReferTo::get_param`, `ReplyTo::get_param` and
`MediaDescription::get_generic_attribute_value` now return
`Option<Option<Cow<'_, str>>>` instead of `Option<Option<&str>>`. To migrate, use
`.flatten().as_deref()` where an `Option<&str>` is needed.
