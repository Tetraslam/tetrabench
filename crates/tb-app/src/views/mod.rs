//! The six workspaces. Each owns its state, its keys and its drawing.

pub mod diff;
pub mod engines;
pub mod pareto;
pub mod runs;
pub mod tasks;
pub mod trajectory;

use rune::Tx;

use crate::app::{App, Press, View};

/// A key and what it does, for the hint bar.
pub type Hint = (&'static [&'static str], &'static str);

pub fn on_key(s: &mut App, press: Press, tx: &mut Tx) -> bool {
    match s.view {
        View::Runs => runs::on_key(s, press, tx),
        View::Trajectory => trajectory::on_key(s, press, tx),
        View::Pareto => pareto::on_key(s, press, tx),
        View::Diff => diff::on_key(s, press, tx),
        View::Tasks => tasks::on_key(s, press, tx),
        View::Engines => engines::on_key(s, press, tx),
    }
}

pub fn hints(s: &App) -> Vec<Hint> {
    match s.view {
        View::Runs => runs::hints(s),
        View::Trajectory => trajectory::hints(s),
        View::Pareto => pareto::hints(s),
        View::Diff => diff::hints(s),
        View::Tasks => tasks::hints(s),
        View::Engines => engines::hints(s),
    }
}
