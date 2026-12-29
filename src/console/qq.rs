use anyhow::Result;
use smaragdine::{brigadier::prelude::*, commands};

use crate::console::Src;

pub(super) fn register(d: &mut CommandDispatcher<Src>) {
    commands!(d, {
        literal("qq") => {
            literal("dump") => {
                run: show_dump_status;
                literal("on") => { run: enable_dump; };
                literal("off") => { run: disable_dump; };
            };
            literal("send") => {
                run: show_send_status;
                boolean("enabled") => { run: set_send; };
            };
        };
    });
}

fn show_dump_status(ctx: &CommandContext<Src>) -> Result<i32> {
    let enabled = ctx.source.state().is_qq_dump_enabled();
    let status = if enabled { "on" } else { "off" };
    ctx.source.printer().print(format!("qq dump: {status}"));
    Ok(1)
}

fn enable_dump(ctx: &CommandContext<Src>) -> Result<i32> {
    ctx.source.state().set_qq_dump(true);
    ctx.source.printer().print("qq dump: on");
    Ok(1)
}

fn disable_dump(ctx: &CommandContext<Src>) -> Result<i32> {
    ctx.source.state().set_qq_dump(false);
    ctx.source.printer().print("qq dump: off");
    Ok(1)
}

fn show_send_status(ctx: &CommandContext<Src>) -> Result<i32> {
    let enabled = ctx.source.state().is_qq_send_enabled();
    ctx.source.printer().print(format!("qq send: {enabled}"));
    Ok(1)
}

fn set_send(ctx: &CommandContext<Src>) -> Result<i32> {
    let enabled = get_bool(ctx, "enabled").unwrap_or(true);
    ctx.source.state().set_qq_send(enabled);
    ctx.source.printer().print(format!("qq send: {enabled}"));
    Ok(1)
}
