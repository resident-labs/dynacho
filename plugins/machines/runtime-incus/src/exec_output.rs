//! Capture both streams in the guest and fetch one complete, bounded result.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nacho_contracts::http::HttpResponse;

use crate::client::IncusExecRes;
use crate::host::HostError;
use crate::tools::shell_quote;

const SCRATCH: &str = "/tmp/.nacho-incus-exec";
const STREAM_LIMIT: usize = 256 * 1024;
const RESULT_LIMIT: usize = (2 * STREAM_LIMIT).div_ceil(3) * 4 + 64;

pub(crate) struct Capture {
    pub(crate) command: String,
    pub(crate) result_path: String,
}

impl Capture {
    pub(crate) fn new(command: &str) -> Result<Self, HostError> {
        // Unlike a host counter, this is also unique across WASM instances and host restarts.
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|err| HostError::new("rng_failed", err.to_string()))?;
        let dir = format!("{SCRATCH}/exec-{:032x}", u128::from_le_bytes(id));
        let command = shell_quote(command);
        // One hour is well beyond the operation wait. Reclaim at most 32 old captures per
        // command; never remove another invocation's fresh files, including on handoff.
        let command = format!(
            r#"scratch={SCRATCH}
(umask 077; mkdir -p "$scratch") || exit 125
find "$scratch" -mindepth 1 -maxdepth 1 -type d -name 'exec-*' -mmin +60 -print 2>/dev/null |
    head -n 32 | while IFS= read -r old; do
        case "${{old##*/}}" in exec-*) rm -rf -- "$scratch/${{old##*/}}";; esac
    done
dir={dir}
(umask 077; mkdir "$dir") || exit 125
sh -lc {command} >"$dir/out" 2>"$dir/err"
rc=$?
head -c {STREAM_LIMIT} "$dir/out" >"$dir/out.cap" &&
head -c {STREAM_LIMIT} "$dir/err" >"$dir/err.cap" &&
olen=$(wc -c <"$dir/out.cap") && elen=$(wc -c <"$dir/err.cap") &&
{{ printf '%s %s %s\n' "$rc" "$olen" "$elen" &&
   cat "$dir/out.cap" "$dir/err.cap" | base64 -w0; }} >"$dir/result.tmp" &&
mv -- "$dir/result.tmp" "$dir/result" || exit 125
rm -f -- "$dir/out" "$dir/err" "$dir/out.cap" "$dir/err.cap"
exit "$rc""#
        );
        Ok(Self {
            command,
            result_path: format!("{dir}/result"),
        })
    }

    pub(crate) fn range() -> String {
        format!("bytes=0-{}", RESULT_LIMIT - 1)
    }
}

pub(crate) fn decode(resp: &HttpResponse, exit_code: i32) -> Result<IncusExecRes, HostError> {
    let invalid = || {
        HostError::new(
            "incus_exec_invalid_result",
            "Incus exec result was incomplete or invalid",
        )
    };
    if !matches!(resp.status, 200 | 206) {
        return Err(HostError::new(
            "incus_exec_missing_result",
            format!("Incus exec result file unavailable (HTTP {})", resp.status),
        ));
    }
    // Nacho also base64-encodes octet-stream HTTP bodies. Bound that form before decoding.
    if resp.body.len() > RESULT_LIMIT.div_ceil(3) * 4 {
        return Err(invalid());
    }
    let body = crate::client::decode_http_body(resp);
    if body.is_empty() || body.len() > RESULT_LIMIT {
        return Err(invalid());
    }
    if resp.status == 206 {
        let complete = format!("bytes 0-{}/{}", body.len() - 1, body.len());
        if !resp
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-range") && v == &complete)
        {
            return Err(invalid());
        }
    }
    let (header, encoded) = body.split_once('\n').ok_or_else(invalid)?;
    let mut fields = header.split_whitespace();
    let status = fields.next().and_then(|v| v.parse::<i32>().ok());
    let stdout_len = fields
        .next()
        .and_then(|v| v.parse::<usize>().ok())
        .ok_or_else(invalid)?;
    let stderr_len = fields
        .next()
        .and_then(|v| v.parse::<usize>().ok())
        .ok_or_else(invalid)?;
    if status != Some(exit_code)
        || fields.next().is_some()
        || stdout_len > STREAM_LIMIT
        || stderr_len > STREAM_LIMIT
    {
        return Err(invalid());
    }
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid())?;
    if bytes.len() != stdout_len + stderr_len {
        return Err(invalid());
    }
    Ok(IncusExecRes {
        exit_code,
        stdout: String::from_utf8_lossy(&bytes[..stdout_len]).into_owned(),
        stderr: String::from_utf8_lossy(&bytes[stdout_len..]).into_owned(),
    })
}
