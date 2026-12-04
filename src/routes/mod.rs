pub mod category;
pub mod video;

use actix_web::web;

/// Routes a browser calls directly, so they sit outside the API-key check.
/// Registered before [`configure`]'s scope.
pub fn configure_public(cfg: &mut web::ServiceConfig) {
    video::configure_public(cfg);
}

/// Everything under `/api` that needs `X-Api-Key`, relative to that scope.
pub fn configure(cfg: &mut web::ServiceConfig) {
    video::configure(cfg);
    category::configure(cfg);
}
