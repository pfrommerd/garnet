//! Components adapted from the MIT-licensed Topcoat UI v0.6.2 registry.
//! The embedded stylesheet provides their styling instead of Tailwind.

use topcoat::Result;
use topcoat::view::{Attributes, View, class, component, view};

// Adapted from examples/ui/src/components/button.rs.
#[component]
pub async fn button(#[default] mut attrs: Attributes, #[default] child: View) -> Result {
    view! {
        <button class=(class!("button", attrs.remove("class"))) (attrs)>(child)</button>
    }
}

// Adapted from examples/ui/src/components/badge.rs.
#[component]
pub async fn badge(#[default] mut attrs: Attributes, #[default] child: View) -> Result {
    view! {
        <span class=(class!("badge", attrs.remove("class"))) (attrs)>(child)</span>
    }
}

#[component]
pub async fn dropdown_menu_content(#[default] mut attrs: Attributes, #[default] child: View) -> Result {
    view! { <div class=(class!("switch-options dropdown-menu", attrs.remove("class"))) popover="auto" role="menu" (attrs)>(child)</div> }
}

#[component]
pub async fn dropdown_menu_item(#[default] mut attrs: Attributes, #[default] child: View) -> Result {
    view! { <button type="button" role="menuitem" class=(class!("dropdown-item", attrs.remove("class"))) (attrs)>(child)</button> }
}

#[component]
pub async fn text_input(#[default] mut attrs: Attributes) -> Result {
    view! { <input type="text" class=(class!("text-input", attrs.remove("class"))) (attrs)> }
}
