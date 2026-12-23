//! Whole films exported without a GPU, a screen or footage: sources are synthesized with our
//! own writer, drawn by the CPU renderer and decoded back.

mod refusals;
mod release_gate;
mod strict;
mod synthetic;
