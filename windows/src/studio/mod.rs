// Conservé tant que les modules d'écriture et d'audio (writer, voice, sounds, mix,
// pipeline réel) ne consomment pas encore toute l'API publique de Studio.
#![allow(dead_code)]

pub mod jobs;
pub mod model;
pub mod pipeline;
pub mod script;
pub mod service;
pub mod sources;
pub mod store;
