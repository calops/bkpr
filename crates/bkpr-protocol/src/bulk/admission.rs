use crate::Payload;
use serde_json::{Value, json};

/// Nonterminal upload admission or status. A finalized upload returns a descriptor instead.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    /// This connection accepts bulk upload bytes now.
    Ready,
    /// The scoped key has a transfer in progress; do not start another one.
    Active,
    /// No active or retained upload matches this key.
    Missing,
}

impl Admission {
    fn field(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Active => "active",
            Self::Missing => "missing",
        }
    }

    /// Recognize exactly one true marker. Contradictory or extended objects are not admission.
    pub fn parse(value: &Value) -> Option<Self> {
        let fields = value.as_object()?;
        if fields.len() != 1 {
            return None;
        }
        let (name, value) = fields.iter().next()?;
        if value.as_bool() != Some(true) {
            return None;
        }
        [Self::Ready, Self::Active, Self::Missing]
            .into_iter()
            .find(|marker| marker.field() == name)
    }

    /// Encode the marker as the native control reply for this connection.
    pub fn into_payload(self) -> Payload {
        Payload::Control(json!({(self.field()): true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_control_reply_never_admits_a_stream() {
        for value in [
            json!({"ready": true, "active": true}),
            json!({"ready": true, "error": "revoked"}),
            json!({"ready": "true"}),
            json!({"ready": false}),
        ] {
            assert_eq!(Admission::parse(&value), None);
        }
    }
}
