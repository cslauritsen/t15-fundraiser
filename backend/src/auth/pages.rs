//! HTML helpers shared by the auth pages. The page shell and styling live in `admin.rs`
//! (`ADMIN_STYLE`, `page`, `private_page`, `html_escape`, `foreign_origin`, all `pub(crate)`);
//! the later auth agents add their page builders here.

#[allow(unused_imports)]
pub(crate) use crate::admin::{ADMIN_STYLE, foreign_origin, html_escape, page, private_page};
