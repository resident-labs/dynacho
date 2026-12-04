use base64::{Engine as _, engine::general_purpose::STANDARD};
use nacho_contracts::http::HttpResponse;

use crate::client::{IncusExecRes, decode_http_body, is_instance_not_found};
use crate::host::HostError;
use crate::tools::shell_quote;

pub(crate) const CAPTURE_FAILURE: i32 = 125;
pub(super) const SCRATCH: &str = "/var/lib/nacho/incus-exec";
const STREAM_LIMIT: usize = 256 * 1024;
const STREAM_WITH_OVERFLOW_BYTE: usize = STREAM_LIMIT + 1;
const RESULT_LIMIT: usize = (2 * STREAM_WITH_OVERFLOW_BYTE).div_ceil(3) * 4 + 64;

pub(crate) struct Capture {
    pub(crate) command: String,
    pub(crate) result_path: String,
}

impl Capture {
    pub(crate) fn new(command: &str) -> Result<Self, HostError> {
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|err| HostError::new("rng_failed", err.to_string()))?;
        let dir = format!("{SCRATCH}/exec-{:032x}", u128::from_le_bytes(id));
        let command = shell_quote(command);
        let command = format!(
            r#"scratch={SCRATCH}
(umask 077; mkdir -p "$scratch") || exit {CAPTURE_FAILURE}
find "$scratch" -mindepth 2 -maxdepth 2 -type f -path "$scratch/exec-*/result" -mmin +60 -print 2>/dev/null |
    head -n 32 | while IFS= read -r result; do
        old=${{result%/result}}
        case "${{old##*/}}" in exec-*) rm -rf -- "$scratch/${{old##*/}}";; esac
    done
dir={dir}
(umask 077; mkdir "$dir") || exit {CAPTURE_FAILURE}
sh -lc {command} >"$dir/out" 2>"$dir/err"
rc=$?
head -c {STREAM_WITH_OVERFLOW_BYTE} "$dir/out" >"$dir/out.cap" &&
head -c {STREAM_WITH_OVERFLOW_BYTE} "$dir/err" >"$dir/err.cap" &&
olen=$(wc -c <"$dir/out.cap") && elen=$(wc -c <"$dir/err.cap") &&
{{ printf '%s %s %s\n' "$rc" "$olen" "$elen" &&
   cat "$dir/out.cap" "$dir/err.cap" | base64 -w0; }} >"$dir/result.tmp" &&
mv -- "$dir/result.tmp" "$dir/result" || exit {CAPTURE_FAILURE}
rm -f -- "$dir/out" "$dir/err" "$dir/out.cap" "$dir/err.cap"
exit 0"#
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

pub(crate) fn decode(resp: &HttpResponse) -> Result<IncusExecRes, HostError> {
    if !matches!(resp.status, 200 | 206) {
        let detail = if resp.body.len() <= 1024 && is_instance_not_found(resp) {
            ": Instance not found"
        } else {
            ""
        };
        return Err(HostError::new(
            "incus_exec_missing_result",
            format!(
                "Incus exec wrapper reported success, but the result file was unavailable (HTTP {}){detail}",
                resp.status
            ),
        ));
    }
    if resp.body.len() > RESULT_LIMIT.div_ceil(3) * 4 {
        return Err(invalid_result());
    }
    let body = decode_http_body(resp);
    if body.is_empty() || body.len() > RESULT_LIMIT {
        return Err(invalid_result());
    }
    if resp.status == 206 {
        let complete = format!("bytes 0-{}/{}", body.len() - 1, body.len());
        if !resp
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-range") && v == &complete)
        {
            return Err(invalid_result());
        }
    }
    decode_frame(&body)
}

fn invalid_result() -> HostError {
    HostError::new(
        "incus_exec_invalid_result",
        "Incus exec result was incomplete or invalid",
    )
}

fn decode_frame(body: &str) -> Result<IncusExecRes, HostError> {
    let (header, encoded) = body.split_once('\n').ok_or_else(invalid_result)?;
    let mut fields = header.split_whitespace();
    let exit_code = fields
        .next()
        .and_then(|v| v.parse::<u8>().ok())
        .ok_or_else(invalid_result)?;
    let mut lengths = fields.map(str::parse::<usize>);
    let (Some(Ok(stdout_len)), Some(Ok(stderr_len)), None) =
        (lengths.next(), lengths.next(), lengths.next())
    else {
        return Err(invalid_result());
    };
    if stdout_len > STREAM_WITH_OVERFLOW_BYTE || stderr_len > STREAM_WITH_OVERFLOW_BYTE {
        return Err(invalid_result());
    }
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid_result())?;
    if bytes.len() != stdout_len + stderr_len {
        return Err(invalid_result());
    }
    if stdout_len > STREAM_LIMIT || stderr_len > STREAM_LIMIT {
        return Err(HostError::new(
            "incus_exec_output_too_large",
            format!("Incus command ran, but stdout or stderr exceeded {STREAM_LIMIT} bytes"),
        ));
    }
    Ok(IncusExecRes {
        exit_code: i32::from(exit_code),
        stdout: String::from_utf8_lossy(&bytes[..stdout_len]).into_owned(),
        stderr: String::from_utf8_lossy(&bytes[stdout_len..]).into_owned(),
    })
}
