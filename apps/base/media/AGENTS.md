# Project agent memory

This file is the project's committed home for project-intrinsic agent knowledge: build, test, release, architecture, and sharp-edge notes that should travel with the code.

- Correct entries that work proves wrong; add new ones only by deliberate maintainer choice, never as routine task output.

## Media

- Store and serve files through `Media` (`base/media.store`, `README.md`), not hand-rolled `std::fs` writes or your own download handler: it owns the private-disk rules, libmagic type checks, tenant scoping and the signed route, and none of them can be bolted on afterwards.
- Build stream headers with `StreamFile::delivery` / `FileStream::delivery` (`src/response.rs`); only public raster images render inline and only `player_delivery` (a media element's request) keeps an audio type, so never set `content-type` from stored metadata yourself.
- A route that sends stored bytes uses `open_signed_asset`/`open_attachment` (`FileStream`, `src/streams.rs`), not `read_signed_asset` into a body: the open forms stream from disk under the stream-slot bound and hold no pooled connection while sending; `read_signed_asset` loads the whole file and waits for a load slot.
- A call that writes, reads, streams or removes stored bytes takes `db: &mut Db` (the request's or job's unit of work, ADR 38) so Media releases any idle pooled connection across upload inspection, load-slot waits and disk I/O, and owns its own registering transaction because files and rows cannot share a rollback; use `register_original`/`register_derivative` inside your own `MutationTransaction` only for bytes you already placed.
- Private files for your records go through `upload_attachment`/`submit_attachments`/`open_attachment` (`src/attachments.rs`), never `register_original` with `NewAsset::private`, a stored asset id or your own download route. The attachment path keeps submitted evidence immutable and rechecks the tenant and owner. Override `SubjectOwner::authorize_attachment` for independently removable files on a shared subject ([Subject owners](README.md#subject-owners)).
- A file too large to hold (a call recording) goes through `upload_attachment_stream` with an `AsyncRead`, never read into a `Vec` for `upload_attachment`: only the stream form checks size, type and SHA-256 chunk by chunk under `media.stream_max_bytes`. Audio needs your `SubjectOwner::accepts_audio`, not a wider `Rules` list (README, Streamed attachments and Audio).
- A background job that receives files (mail import, connector) calls the same attachment API with its `SystemAuthentication::for_system` scope, never `register_original` or a person's scope; your `SubjectOwner` must refuse principals it does not expect (README, "Stored by a system principal").
- Store the attachment ULID (`public_id`), not an asset id; call `submit_attachments` inside your own transaction so a rollback undoes the binding, and send bytes with `FileStream::delivery(true)`.

## Maintaining this file

Keep this file for knowledge useful to almost every future agent session in this project.
Do not repeat what the codebase already shows; point to the authoritative file or command instead.
Prefer rewriting or pruning existing entries over appending new ones.
When updating this file, preserve this bar for all agents and keep entries concise.
