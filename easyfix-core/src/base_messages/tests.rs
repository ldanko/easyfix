use super::MsgTypeBase;
use crate::basic_types::MsgTypeField;

#[test]
fn msg_type_base_round_trips_all_admin_variants_and_rejects_others() {
    for &variant in MsgTypeBase::ALL {
        let field = variant.raw_value();
        assert_eq!(MsgTypeBase::from_field(field), Some(variant));
        assert_eq!(MsgTypeBase::from_bytes(field.as_bytes()), Some(variant));
        assert_eq!(MsgTypeBase::try_from(field), Ok(variant));
    }

    for non_admin_field in [&b"D"[..], &b"ZZ"[..]] {
        let field = MsgTypeField::from_bytes(non_admin_field).unwrap();
        assert_eq!(MsgTypeBase::from_bytes(non_admin_field), None);
        assert_eq!(MsgTypeBase::from_field(field), None);
        assert_eq!(MsgTypeBase::try_from(field), Err(()));
    }

    for invalid_bytes in [&b""[..], &b"ABC"[..]] {
        assert_eq!(MsgTypeBase::from_bytes(invalid_bytes), None);
    }
}
