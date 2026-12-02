//! Components adapted from the MIT-licensed Topcoat UI v0.6.2 registry.
//! Their classes are implemented by the embedded stylesheet instead of Tailwind.

use topcoat::Result;
use topcoat::view::{Attributes, View, class, component, view};

// Adapted from examples/ui/src/components/badge.rs.
#[component]
pub async fn badge(#[default] mut attrs: Attributes, #[default] child: View) -> Result {
    view! {
        <span class=(class!("badge", attrs.remove("class"))) (attrs)>(child)</span>
    }
}

// Adapted from examples/ui/src/components/button.rs.
#[component]
pub async fn button(#[default] mut attrs: Attributes, #[default] child: View) -> Result {
    view! {
        <button class=(class!("button", attrs.remove("class"))) (attrs)>(child)</button>
    }
}
