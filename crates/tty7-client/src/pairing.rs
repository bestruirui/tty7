use std::io;

pub fn encode(info: &tty7_proto::v1::PairingInfo) -> String {
    use base64::Engine;
    format!(
        "tty7pair:{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(info).unwrap())
    )
}

pub fn decode(code: &str) -> io::Result<tty7_proto::v1::PairingInfo> {
    use base64::Engine;
    let code = code
        .trim()
        .strip_prefix("tty7pair:")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid pairing code"))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(code)
        .map_err(io::Error::other)?;
    let info: tty7_proto::v1::PairingInfo =
        serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if info.host_id.is_none()
        || info.host_name.is_none()
        || info.secret.is_none()
        || info.machine.is_none()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pairing code is incomplete",
        ));
    }
    Ok(info)
}
