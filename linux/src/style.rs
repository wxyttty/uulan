//! GTK CSS for the native session window and file browser.

pub fn css(dark: bool) -> String {
    let (
        bg,
        fg,
        border,
        input_border,
        ring,
        accent,
        muted_bg,
        muted,
        secondary,
        secondary_hover,
        secondary_active,
        primary,
        primary_hover,
        primary_active,
        primary_fg,
        success,
        warning,
        danger,
        popover_bg,
        list_bg,
        list_hover,
        sidebar_bg,
        _sidebar_fg,
        sidebar_border,
        sidebar_accent,
        sidebar_accent_fg,
        title_bg,
        status_bg,
        group_bg,
        input_bg,
        switch_bg,
        switch_thumb,
        switch_on,
        tab_bg,
        tab_border,
        tab_fg,
    ) = if dark {
        (
            "#282c33", "#dce0e5", "#363c46", "#464b57", "#74ade8", "#363c46", "#2f343e", "#a9afbc",
            "#2f343e", "#363c46", "#454a56", "#3b7dd8", "#4789e2", "#316dc2", "#ffffff", "#a1c181",
            "#dec184", "#d07277", "#2f343e", "#2f343e", "#363c46", "#2f343e", "#dce0e5", "#363c46",
            "#454a56", "#dce0e5", "#3b414d", "#3b414d", "#2f343e", "#282c33", "#454a56", "#dce0e5",
            "#74ade8", "#3a3a3a", "#4a4a4a", "#dce0e5",
        )
    } else {
        (
            "#fafafa", "#242529", "#dfdfe0", "#c9c9ca", "#5c78e2", "#dfdfe0", "#ebebec", "#58585a",
            "#ebebec", "#dfdfe0", "#cacaca", "#4a6ad8", "#5c78e2", "#3d5cc8", "#ffffff", "#669f59",
            "#a48819", "#d36151", "#ffffff", "#ffffff", "#ebebec", "#ebebec", "#242529", "#dfdfe0",
            "#d6d6d8", "#242529", "#dcdcdd", "#dcdcdd", "#ffffff", "#ffffff", "#cacaca", "#ffffff",
            "#5c78e2", "#ffffff", "#d0d0d0", "#242529",
        )
    };
    format!(
        r#"
        * {{ outline-color: {ring}; }}
        window.main-window {{ background-color: {bg}; color: {fg}; font-size: 14px; }}
        window.main-window headerbar {{ background-color: {title_bg}; color: {fg}; border-bottom: 1px solid {border}; box-shadow: none; min-height: 38px; padding: 0 8px; }}
        window.session-window headerbar {{ background-color: {title_bg}; color: {fg}; border-bottom: 1px solid {border}; box-shadow: none; min-height: 38px; padding: 0 8px; }}
        window.browse-window headerbar {{ background-color: {title_bg}; color: {fg}; box-shadow: none; min-height: 38px; padding: 0 8px; }}
        window.browse-window, window.session-window {{ background-color: {bg}; color: {fg}; }}
        .side-nav {{ background-color: {sidebar_bg}; border-right: 1px solid {sidebar_border}; padding: 6px; }}
        .nav-btn {{ background: transparent; background-image: none; border: none; box-shadow: none; padding: 5px 6px; min-height: 20px; border-radius: 5px; color: {muted}; }}
        .nav-btn:hover {{ background-color: {accent}; color: {fg}; }}
        .nav-btn-selected {{ background-color: {sidebar_accent}; color: {sidebar_accent_fg}; }}
        button {{ background-image: none; background-color: {secondary}; color: {fg}; border: 1px solid {border}; border-radius: 6px; padding: 4px 11px; min-height: 24px; box-shadow: none; }}
        button:hover {{ background-color: {secondary_hover}; }}
        button:active {{ background-color: {secondary_active}; }}
        button.flat {{ background-color: transparent; background-image: none; border-color: transparent; box-shadow: none; }}
        button.flat:hover {{ background-color: {accent}; }}
        button.primary-btn, button.suggested-action {{ background-color: {primary}; border-color: {primary}; color: {primary_fg}; font-weight: 600; padding: 6px 16px; }}
        button.primary-btn:hover, button.suggested-action:hover {{ background-color: {primary_hover}; border-color: {primary_hover}; }}
        button.primary-btn:active, button.suggested-action:active {{ background-color: {primary_active}; }}
        button:disabled {{ opacity: 0.45; }}
        entry, passwordentry {{ background-color: {input_bg}; color: {fg}; border: 1px solid {input_border}; border-radius: 6px; min-height: 28px; padding: 2px 8px; box-shadow: none; }}
        entry:focus, entry:focus-within {{ border-color: {ring}; box-shadow: 0 0 0 1px {ring}; }}
        combobox.combo button {{ background-color: {secondary}; color: {fg}; border: 1px solid {input_border}; border-radius: 6px; padding: 3px 10px; min-height: 26px; }}
        combobox.combo button:hover {{ background-color: {secondary_hover}; }}
        switch {{ background-color: {switch_bg}; border: none; border-radius: 999px; box-shadow: none; }}
        switch:checked {{ background-color: {switch_on}; }}
        switch > slider {{ background-color: {switch_thumb}; box-shadow: none; }}
        checkbutton check {{ background-color: {secondary}; border: 1px solid {input_border}; border-radius: 4px; }}
        checkbutton check:checked {{ background-color: {primary}; border-color: {primary}; color: {primary_fg}; }}
        .section-title {{ font-weight: 500; font-size: 14px; color: {muted}; margin-top: 8px; }}
        .page-title {{ font-weight: 600; font-size: 18px; }}
        .page-desc {{ font-size: 14px; color: {muted}; }}
        .dim {{ font-size: 14px; color: {muted}; }}
        .small {{ font-size: 13px; }}
        .error {{ color: {danger}; }}
        .ok {{ color: {success}; }}
        .warn {{ color: {warning}; }}
        .card {{ background-color: {group_bg}; border-radius: 8px; padding: 0; border: 1px solid {border}; }}
        .card-body {{ padding: 12px 16px; }}
        .row-sep {{ border-top: 1px solid {border}; }}
        .device-row {{ background-color: transparent; background-image: none; border: none; border-radius: 6px; padding: 8px 12px; box-shadow: none; }}
        .device-row:hover {{ background-color: {list_hover}; }}
        .device-selected {{ background-color: alpha({primary}, 0.16); }}
        .device-name {{ font-weight: 600; font-size: 14px; }}
        .device-sub {{ font-size: 14px; color: {muted}; }}
        .tag {{ font-size: 12px; padding: 1px 6px; border-radius: 4px; background-color: {muted_bg}; border: 1px solid {border}; color: {muted}; }}
        .status-bar {{ background-color: {status_bg}; border-top: 1px solid {border}; min-height: 26px; padding: 2px 12px; font-size: 12px; color: {muted}; }}
        .mono {{ font-family: monospace; }}
        .password-big {{ font-family: monospace; font-size: 16px; font-weight: 600; }}
        .status-dot {{ min-width: 7px; min-height: 7px; border-radius: 999px; }}
        .dot-green {{ background-color: {success}; }}
        .dot-ring {{ background-color: {ring}; }}
        .dot-dim {{ background-color: alpha({muted}, 0.5); }}
        .video-area {{ background-color: #000000; }}
        .osd {{ background-color: rgba(0, 0, 0, 0.78); color: #ffffff; padding: 12px 18px; border-radius: 10px; font-size: 15px; }}
        .session-title {{ font-weight: 600; }}
        .session-stats {{ font-size: 12px; color: {muted}; }}
        .toolbar-btn {{ background: transparent; background-image: none; border: none; box-shadow: none; padding: 2px 7px; border-radius: 6px; min-height: 22px; color: {fg}; }}
        .toolbar-btn:hover {{ background-color: {accent}; }}
        .toolbar-btn-active {{ background-color: alpha({primary}, 0.28); }}
        .display-tab {{ background: transparent; background-image: none; border: 1px solid transparent; box-shadow: none; font-size: 12px; padding: 1px 10px; border-radius: 7px; min-height: 20px; color: {muted}; }}
        .display-tab:hover {{ background-color: {accent}; color: {fg}; }}
        .display-tab-active {{ background-color: {tab_bg}; border-color: {tab_border}; color: {tab_fg}; }}
        .toast {{ background-color: rgba(23, 23, 23, 0.78); color: #ffffff; padding: 8px 14px; border-radius: 10px; border: 1px solid rgba(255, 255, 255, 0.14); font-size: 13px; }}
        .stats-panel {{ background-color: rgba(23, 23, 23, 0.75); color: #ffffff; padding: 10px 14px; border-radius: 12px; min-width: 210px; }}
        .stats-row {{ margin: 0; min-height: 19px; }}
        .stats-name {{ color: rgba(255, 255, 255, 0.66); font-size: 12px; }}
        .stats-value {{ color: #ffffff; font-size: 12px; font-family: monospace; }}
        .transfer-panel {{ background-color: rgba(18, 20, 24, 0.88); color: #ffffff; padding: 8px 12px; border-radius: 10px; min-width: 330px; }}
        .transfer-title {{ color: #ffffff; font-weight: 600; font-size: 12px; }}
        .transfer-detail {{ color: rgba(255, 255, 255, 0.65); font-size: 11px; }}
        .transfer-panel progressbar trough {{ min-height: 4px; }}
        .fab {{ background-color: #ffffff; color: #202124; border: none; border-radius: 11px; padding: 0; box-shadow: 0 2px 8px rgba(0,0,0,0.35), 0 0 0 1px rgba(0,0,0,0.08); min-height: 0; }}
        .fab:hover {{ background-color: #f1f3f4; }}
        .fab-lip {{ background-color: #ffffff; border: none; border-radius: 6px; padding: 0; box-shadow: 0 1px 4px rgba(0,0,0,0.3); min-height: 0; }}
        .fab-dash {{ background-color: rgba(0, 0, 0, 0.28); border-radius: 2px; }}
        popover.uulan-menu > contents {{ background-color: {popover_bg}; color: {fg}; border-radius: 8px; padding: 4px; border: 1px solid {border}; }}
        .uulan-menu-title {{ font-weight: 600; font-size: 13px; padding: 6px 10px; color: {muted}; }}
        .uulan-menu-header {{ font-size: 12px; padding: 6px 10px 2px; color: {muted}; }}
        .uulan-menu-item {{ background: transparent; background-image: none; border: none; box-shadow: none; padding: 4px 8px; border-radius: 5px; min-height: 22px; color: {fg}; }}
        .uulan-menu-item:hover, .uulan-menu-item:focus {{ background-color: {list_hover}; }}
        .uulan-menu-keys {{ font-size: 12px; color: {muted}; }}
        .uulan-menu-back {{ font-weight: 600; }}
        .uulan-menu-sep {{ margin: 3px 6px; background-color: {border}; }}
        .uulan-menu-danger {{ color: {danger}; }}
        popover.uulan-menu-dark > contents {{ background-color: rgba(23, 23, 23, 0.94); color: #ffffff; border-color: rgba(255, 255, 255, 0.12); }}
        popover.uulan-menu-dark .uulan-menu-item {{ color: #ffffff; }}
        popover.uulan-menu-dark .uulan-menu-item:hover, popover.uulan-menu-dark .uulan-menu-item:focus {{ background-color: rgba(255, 255, 255, 0.10); }}
        popover.uulan-menu-dark .uulan-menu-header, popover.uulan-menu-dark .uulan-menu-keys {{ color: rgba(255, 255, 255, 0.58); }}
        popover.uulan-menu-dark .uulan-menu-sep {{ background-color: rgba(255, 255, 255, 0.12); }}
        popover.uulan-menu-dark .uulan-menu-danger {{ color: #ff6b6b; }}
        .browse-head {{ padding: 6px 10px; background-color: {list_bg}; border-bottom: 1px solid {border}; }}
        .browse-head button {{ background: transparent; background-image: none; border: none; box-shadow: none; padding: 4px 8px; font-weight: 600; color: {muted}; }}
        .browse-head button:hover {{ color: {fg}; background-color: {list_hover}; }}
        .browse-row-name {{ font-weight: 500; }}
        .browse-row-dim {{ font-size: 12px; color: {muted}; }}
    "#
    )
}
