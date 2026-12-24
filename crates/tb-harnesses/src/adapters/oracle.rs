//! Oracle: runs the task's reference solution.

use anyhow::Result;

use crate::registry::{HarnessInvocation, HarnessRunContext};

pub(super) fn build(ctx: &HarnessRunContext) -> Result<HarnessInvocation> {
    let mut argv = vec!["bash".to_owned(), "/solution/solve.sh".to_owned()];
    argv.extend(ctx.extra_args.iter().cloned());
    Ok(HarnessInvocation {
        argv,
        env: ctx.env.clone(),
        files: Default::default(),
        workdir: ctx.workdir.clone(),
    })
}
