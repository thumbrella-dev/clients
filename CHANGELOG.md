# Thumbrella clients changelog

## Development

- Add `upload` field or `UploadInfo` for requests  /typescript /rust /python
- Remove `url` field from all Media results  /typescript /rust /python
- Ensure Media has is_fresh (or isFresh) on all clients  /typescript /rust
- Remove is_fresh check on Result  /python

## 2.3.1 - 2026/11/04 

- Support "cache: uncached" on requests  /typescript /python /rust

## 2.3.0 - 2026/11/03

- Browser `tbr-thumb` starts with a best precached image  /typescript
- Internal caches updated with server "not modified" results  /typescript
- Remove semi-internal browser `BatchedClient`  /typescript
- `tbrSetup` properly registers browser side caches  /typescript
- Simplify urls for cache lookups  /typescript /python /rust
- Add Client.connect attribute  /typescript /python /rust
- Allow optionally defined key for each url request  /typescript /python /rust
- Add Result.key attribute  /typescript /python /rust

## 2.0.0 - 2026/10/11

- Add Result.pin url  /typescript /python /rust
- Update typescript to 7  /typescript
- Attestation for bundled js  /typescript
- Fix intermediate stream tracking  /typescript
- Improve connection errors with verify  /typescript /python /rust

## 1.4.0 - 2026/08/21

Rust streaming support completed. 

- Rust streaming implemented with dependency  /rust
- Rust integrate thumbnail binary buffer for loading into image libraries  /rust
- Rust Result 'media' property is not optional  /rust
- Remove legacy exported element.js, now use browser.js for everything  /typescript
- Align User-Agent to `thumbrella-<lang>/<major>.<minor>`  /typescript /python /rust
- Client batch size limited to 12 items  /typescript /python /rust
- Consistent connect string across implementations  /typescript /python /rust
