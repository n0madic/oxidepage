//! `HTMLDetailsElement`. What a closed one hides, and the `toggle` event it owes
//! for a change, follow from the attribute (`oxidepage_dom::details`).

use crate::imp::reflect::bool_reflector;

bool_reflector!(open, set_open, "open");
