use bsl_metadata::MdoType;

pub(super) fn russian_plural(mdo_type: MdoType) -> &'static str {
    if mdo_type.russian_plural().is_some() || mdo_type == MdoType::PaletteColor {
        bsl_metadata::mdo_collections::for_mdo_type(mdo_type).ru_plural
    } else {
        ""
    }
}
