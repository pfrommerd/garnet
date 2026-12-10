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

// Native equivalent of shadcn's Radix Toggle, with server-controlled state.
#[component]
pub async fn toggle(
    pressed: bool,
    #[default] mut attrs: Attributes,
    #[default] child: View,
) -> Result {
    view! {
        <button class=(class!("toggle", attrs.remove("class"))) data-slot="toggle"
            aria-pressed=(if pressed { "true" } else { "false" })
            data-state=(if pressed { "on" } else { "off" }) (attrs)>(child)</button>
    }
}

/// A toggle whose destination works as a native GET submission without JavaScript.
#[component]
pub async fn toggle_form(
    url: &str,
    pressed: bool,
    #[default] form_attrs: Attributes,
    #[default] attrs: Attributes,
    #[default] child: View,
) -> Result {
    let (target, hash) = url.split_once('#').unwrap_or((url, ""));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let action = if hash.is_empty() {
        path.to_owned()
    } else {
        format!("{path}#{hash}")
    };
    view! {
        <form method="get" action=(&action) (form_attrs)>
            for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
                <input type="hidden" name=(key.as_ref()) value=(value.as_ref())>
            }
            toggle(pressed: pressed, attrs: attrs, (child))
        </form>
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
pub async fn dropdown_menu_content(
    #[default] mut attrs: Attributes,
    #[default] child: View,
) -> Result {
    view! { <div class=(class!("switch-options dropdown-menu", attrs.remove("class"))) popover="auto" role="menu" (attrs)>(child)</div> }
}

#[component]
pub async fn dropdown_menu_item(
    #[default] mut attrs: Attributes,
    #[default] child: View,
) -> Result {
    view! { <button type="button" role="menuitem" class=(class!("dropdown-item", attrs.remove("class"))) (attrs)>(child)</button> }
}

#[component]
pub async fn text_input(
    #[default] mut attrs: Attributes,
    #[default] input_type: Option<&str>,
) -> Result {
    view! { <input type=(input_type.unwrap_or("text")) class=(class!("text-input", attrs.remove("class"))) (attrs)> }
}

// The shadcn Field pattern: a label, a control, and associated help text.
#[component]
pub async fn field(
    id: &str,
    label: &str,
    description: &str,
    #[default] required: bool,
    #[default] child: View,
) -> Result {
    view! {
        <div class="field">
            <label class="field-label" for=(id)>(label) if required { <span aria-hidden="true">" *"</span> }</label>
            (child)
            <div class="field-description" id=(format!("{id}-description"))>(description)</div>
        </div>
    }
}

// Segmented variant of the Topcoat UI radio group and radio group item.
#[component]
pub async fn radio_group(#[default] mut attrs: Attributes, #[default] child: View) -> Result {
    view! { <div role="radiogroup" class=(class!("radio-segments", attrs.remove("class"))) (attrs)>(child)</div> }
}

#[component]
pub async fn radio_group_item(label: &str, #[default] attrs: Attributes) -> Result {
    view! { <label><input type="radio" (attrs)>(label)</label> }
}
