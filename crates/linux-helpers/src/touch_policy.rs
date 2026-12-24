/// Keep the broker verb limited to an event node and a connector, never a caller-selected D-Bus
/// object, interface or property.
pub fn is_touch_map_safe(node: &[u8], output: &[u8]) -> bool {
    node.len() <= 16
        && node
            .strip_prefix(b"event")
            .is_some_and(|number| !number.is_empty() && number.iter().all(u8::is_ascii_digit))
        && (1..=128).contains(&output.len())
        && output
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(byte))
}
