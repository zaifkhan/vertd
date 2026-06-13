use std::{
    collections::HashMap,
    future::{ready, Ready},
};

use actix_web::{
    body::EitherBody,
    dev::{forward_ready, Service, ServiceRequest, ServiceResponse, Transform},
    web, Error, HttpResponse,
};
use futures_util::future::LocalBoxFuture;
use log::warn;

pub struct Authentication;

impl<S, B> Transform<S, ServiceRequest> for Authentication
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = AuthenticationMiddleware<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(AuthenticationMiddleware { service }))
    }
}

pub struct AuthenticationMiddleware<S> {
    service: S,
}

impl<S, B> Service<ServiceRequest> for AuthenticationMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let expected_token = match req.app_data::<web::Data<String>>() {
            Some(token) => token.clone(),
            None => {
                // VERTD_AUTH_TOKEN was not registered in app state — misconfiguration
                let res = req
                    .into_response(HttpResponse::InternalServerError().finish())
                    .map_into_right_body();
                return Box::pin(ready(Ok(res)));
            }
        };

        // 1. Try Authorization: Bearer <token> header (REST / XHR requests)
        let mut token_from_req: Option<String> = None;
        if let Some(auth_header) = req.headers().get("Authorization") {
            if let Ok(auth_str) = auth_header.to_str() {
                if let Some(token) = auth_str.strip_prefix("Bearer ") {
                    token_from_req = Some(token.to_string());
                }
            }
        }

        // 2. Fall back to ?authToken= query param (browsers cannot set headers during WS upgrade)
        if token_from_req.is_none() {
            if let Ok(params) =
                serde_qs::from_str::<HashMap<String, String>>(req.query_string())
            {
                if let Some(token) = params.get("authToken") {
                    token_from_req = Some(token.clone());
                }
            }
        }

        let path = req.path().to_string();

        let provided = match token_from_req {
            None => {
                warn!("unauthenticated request to {}", path);
                let res = req
                    .into_response(HttpResponse::Unauthorized().finish())
                    .map_into_right_body();
                return Box::pin(ready(Ok(res)));
            }
            Some(t) => t,
        };

        if provided != expected_token.as_str() {
            warn!("invalid auth token for request to {}", path);
            let res = req
                .into_response(HttpResponse::Unauthorized().finish())
                .map_into_right_body();
            return Box::pin(ready(Ok(res)));
        }

        let fut = self.service.call(req);
        Box::pin(async move {
            let res = fut.await?;
            Ok(res.map_into_left_body())
        })
    }
}
