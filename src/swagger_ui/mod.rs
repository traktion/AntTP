//! The Swagger UI, on its own host (see [`crate::reserved_host::SWAGGER_HOST`]).

use actix_web::http::header::ContentType;
use actix_web::web::ServiceConfig;
use actix_web::{mime, web, HttpResponse};
use utoipa_swagger_ui::SwaggerUi;

/// Starts the Swagger UI, and holds all of its configuration.
const INITIALIZER: &str = include_str!("swagger-initializer.js");

pub fn configure(config: &mut ServiceConfig) {
    config
        // the first match is used, so this replaces the one in SwaggerUi
        .route("/swagger-initializer.js", web::get().to(get_initializer))
        .service(SwaggerUi::new("/{_:.*}"));
}

async fn get_initializer() -> HttpResponse {
    HttpResponse::Ok().insert_header(ContentType(mime::APPLICATION_JAVASCRIPT_UTF_8)).body(INITIALIZER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reserved_host::{OPENAPI_PATH, REST_API_HOST};
    use actix_web::test::{call_and_read_body, init_service, TestRequest};
    use actix_web::App;

    #[actix_web::test]
    async fn test_own_initializer_is_served() {
        let app = init_service(App::new().service(web::scope("").configure(configure))).await;
        let body = call_and_read_body(&app, TestRequest::get().uri("/swagger-initializer.js").to_request()).await;
        assert_eq!(body, INITIALIZER);
        let index = call_and_read_body(&app, TestRequest::get().uri("/").to_request()).await;
        assert!(String::from_utf8_lossy(&index).contains("swagger-initializer.js"));
    }

    #[test]
    fn test_initializer_uses_the_api_host() {
        assert!(INITIALIZER.contains(&format!(r#"url: "http://{}{}""#, REST_API_HOST, OPENAPI_PATH)));
        assert!(INITIALIZER.contains(&format!(r"\/\/{}\/", REST_API_HOST.replace('.', r"\."))));
    }
}
