---
section: Fixed
breaking: false
---
Audio and video of one WebRTC peer now share a media stream and a CNAME, so
browsers play them in sync.
A web page that receives both now sees one `MediaStream` with two
tracks, instead of two streams.
