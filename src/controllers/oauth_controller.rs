#![allow(clippy::needless_borrows_for_generic_args)]
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::jwk::JwkSet;
use rocket::State;
use rocket::form::Form;
use rocket::http::{Cookie, CookieJar};
use rocket::response::content::RawHtml;
use rocket::response::{Redirect, Responder};
use rocket::serde::json::Json;

use crate::DbConn;
use crate::config::Config;
use crate::ephemeral::session::UserSession;
use crate::ephemeral::session::ensure_logged_in_and_redirect;
use crate::errors::Either;
use crate::errors::OAuthError::InvalidCookie;
use crate::errors::*;
use crate::http_authentication::BasicAuthentication;
use crate::jwt::JWTBuilder;
use crate::models::client::*;
use crate::models::session::*;
use crate::models::user::*;
use crate::token_store::TokenStore;
use crate::util::split_scopes;

/// See https://openid.net/specs/openid-connect-discovery-1_0.html#ProviderMetadata
#[get("/.well-known/openid-configuration")]
pub async fn get_well_known_openid_configuration<'r>(
	// injected
	config: &State<Config>,
) -> impl Responder<'r, 'static> {
	// FIXME: Should only be serialized once on boot since config is immutable.
	#[derive(Serialize)]
	pub struct OpenidConfiguration {
		pub issuer: String,
		pub authorization_endpoint: String,
		pub token_endpoint: String,
		pub jwks_uri: String,
		pub response_types_supported: Vec<String>,
		pub grant_types_supported: Vec<String>,
		pub userinfo_endpoint: String,
	}
	Json(OpenidConfiguration {
		issuer: config.base_url.clone(),
		authorization_endpoint: config.base_url.clone() + "/oauth/authorize",
		token_endpoint: config.base_url.clone() + "/oauth/token",
		jwks_uri: config.base_url.clone() + "/oauth/jwks",
		response_types_supported: Vec::from(["code".to_string()]),
		grant_types_supported: Vec::from(["authorization_code".to_string()]),
		userinfo_endpoint: config.base_url.clone() + "/current_user",
	})
}

const OAUTH_COOKIE: &str = "ZAUTH_OAUTH";

#[derive(Debug, Deserialize, FromForm, Serialize, UriDisplayQuery)]
pub struct AuthState {
	pub client_id: i32,
	pub client_name: String,
	pub redirect_uri: String,
	pub scope: Option<String>,
	pub client_state: Option<String>,
	pub nonce: Option<String>,
}

impl AuthState {
	pub fn redirect_uri_with_state(&self) -> String {
		let state_param =
			self.client_state.as_ref().map_or(String::new(), |s| {
				format!("state={}", urlencoding::encode(s))
			});
		format!("{}?{}", self.redirect_uri, state_param)
	}

	pub fn from_cookies(cookies: &CookieJar) -> Result<Self> {
		cookies
			.get_private(OAUTH_COOKIE)
			.and_then(|cookie| Self::decode_b64(cookie.value()).ok())
			.ok_or(ZauthError::OAuth(InvalidCookie))
	}

	pub fn into_cookie(self) -> Result<Cookie<'static>> {
		Ok(Cookie::new(OAUTH_COOKIE, self.encode_b64()?))
	}

	pub fn from_req(
		client: Client,
		auth_req: AuthorizationRequest,
	) -> AuthState {
		AuthState {
			client_id: client.id,
			client_name: client.name,
			redirect_uri: auth_req.redirect_uri,
			scope: auth_req.scope,
			client_state: auth_req.state,
			nonce: auth_req.nonce,
		}
	}

	pub fn encode_url(&self) -> String {
		serde_urlencoded::to_string(self).unwrap()
	}

	pub fn encode_b64(&self) -> Result<String> {
		Ok(URL_SAFE_NO_PAD.encode(
			&bincode::serde::encode_to_vec(self, bincode::config::legacy())
				.map_err(InternalError::from)?,
		))
	}

	pub fn decode_b64(state_str: &str) -> Result<AuthState> {
		Ok(bincode::serde::decode_from_slice(
			&URL_SAFE_NO_PAD
				.decode(state_str)
				.map_err(InternalError::from)?,
			bincode::config::legacy(),
		)
		.map_err(InternalError::from)?
		.0)
	}
}

#[derive(Debug, Deserialize, FromForm, Serialize)]
pub struct AuthorizationRequest {
	pub response_type: String,
	pub client_id: String,
	pub redirect_uri: String,
	pub scope: Option<String>,
	pub state: Option<String>,
	pub nonce: Option<String>,
}

#[get("/oauth/authorize?<req..>")]
pub async fn authorize<'r>(
	// from url
	req: AuthorizationRequest,
	// from headers
	cookies: &CookieJar<'_>,
	// injected
	db: DbConn,
) -> Result<impl Responder<'r, 'static> + use<'r>> {
	if !req.response_type.eq("code") {
		// This was NotImplemented error, but it makes no sense for a authorise
		// function not to return an AuthResult
		return Err(ZauthError::from(OAuthError::ResponseTypeMismatch));
	}

	match Client::find_by_name(req.client_id.to_owned(), &db).await {
		Ok(client) => {
			if client.redirect_uri_acceptable(&req.redirect_uri) {
				let client_description = client.description.clone();
				let state = AuthState::from_req(client, req);
				cookies.add_private(state.into_cookie()?);
				Ok(RawHtml(template!("oauth/authorize.html", {
					authorize_post_url: String = uri!(do_authorize).to_string(),
					client_description: String = client_description,
				})))
			} else {
				Err(AuthenticationError::Unauthorized(format!(
					"client with id {} is not authorized to use redirect_uri '{}'",
					req.client_id, req.redirect_uri
				))
				.into())
			}
		},
		_ => Err(AuthenticationError::Unauthorized(format!(
			"client with id {} is not authorized on this server",
			req.client_id
		))
		.into()),
	}
}

#[derive(Debug, FromForm)]
pub struct AuthorizeFormData {
	authorized: bool,
}

#[post("/oauth/authorize", data = "<form>")]
pub async fn do_authorize(
	// from body
	form: Form<AuthorizeFormData>,
	// from headers
	cookies: &CookieJar<'_>,
) -> Result<Redirect> {
	let state = AuthState::from_cookies(cookies)?;
	if form.into_inner().authorized {
		Ok(ensure_logged_in_and_redirect(cookies, uri!(grant_get)))
	} else {
		Ok(authorization_denied(state))
	}
}

#[derive(Debug, FromForm)]
pub struct GrantFormData {
	grant: bool,
}

pub struct UserToken {
	pub user_id: i32,
	pub username: String,
	pub client_id: i32,
	pub client_name: String,
	pub redirect_uri: String,
	pub scope: Option<String>,
	pub nonce: Option<String>,
}

#[get("/oauth/grant")]
pub async fn grant_get<'r>(
	// from headers
	cookies: &CookieJar<'_>,
	session: UserSession,
	// injected
	token_store: &State<TokenStore<UserToken>>,
	db: DbConn,
) -> Result<
	Either<
		impl Responder<'r, 'static> + use<'r>,
		impl Responder<'r, 'static> + use<'r>,
	>,
> {
	let state = AuthState::from_cookies(cookies)?;
	match Client::find(state.client_id, &db).await {
		Ok(client) => {
			if client.needs_grant {
				Ok(Either::Left(RawHtml(template!("oauth/grant.html", {
					client_description: String = client.description.clone(),
				}))))
			} else {
				Ok(Either::Right(
					authorization_granted(
						state,
						session.user,
						token_store.inner(),
					)
					.await,
				))
			}
		},
		_ => Err(ZauthError::not_found("client not found")),
	}
}

#[post("/oauth/grant", data = "<form>")]
pub async fn grant_post<'r>(
	// from body
	form: Form<GrantFormData>,
	// from headers
	cookies: &CookieJar<'_>,
	session: UserSession,
	// injected
	token_store: &State<TokenStore<UserToken>>,
) -> Result<impl Responder<'r, 'static> + use<'r>> {
	let data = form.into_inner();
	let state = AuthState::from_cookies(cookies)?;
	if data.grant {
		Ok(
			authorization_granted(state, session.user, token_store.inner())
				.await,
		)
	} else {
		Ok(authorization_denied(state))
	}
}

async fn authorization_granted(
	state: AuthState,
	user: User,
	token_store: &TokenStore<UserToken>,
) -> Redirect {
	let authorization_code = token_store
		.create_token(UserToken {
			user_id: user.id,
			scope: state.scope.clone(),
			username: user.username.clone(),
			client_id: state.client_id,
			client_name: state.client_name.clone(),
			redirect_uri: state.redirect_uri.clone(),
			nonce: state.nonce.clone(),
		})
		.await;
	let uri = format!(
		"{}&code={}",
		state.redirect_uri_with_state(),
		authorization_code
	);
	Redirect::to(uri)
}

fn authorization_denied(state: AuthState) -> Redirect {
	Redirect::to(format!(
		"{}&error=access_denied",
		state.redirect_uri_with_state()
	))
}

#[derive(Debug, Serialize)]
pub struct TokenSuccess {
	access_token: String,
	token_type: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	id_token: Option<String>,
	expires_in: i64,
}

#[derive(Debug, FromForm)]
pub struct TokenFormData {
	grant_type: String,
	code: Option<String>,
	redirect_uri: Option<String>,
	client_id: Option<String>,
	client_secret: Option<String>,
	scope: Option<String>,
}

pub async fn authorization_code_grant(
	auth: Option<BasicAuthentication>,
	data: TokenFormData,
	config: &State<Config>,
	token_state: &State<TokenStore<UserToken>>,
	jwt_builder: &State<JWTBuilder>,
	db: DbConn,
) -> Result<Json<TokenSuccess>> {
	let token = data
		.code
		.clone()
		.ok_or(ZauthError::from(OAuthError::InvalidRequest))?;
	let data_redirect_uri = data.redirect_uri.clone();
	let token_store = token_state.inner();

	let auth = auth
		.map(|auth| (auth.user, auth.password))
		.or_else(|| Some((data.client_id?, data.client_secret?)))
		.ok_or(ZauthError::from(OAuthError::InvalidRequest))?;

	let client =
		match Client::find_and_authenticate(auth.0.to_string(), &auth.1, &db)
			.await
		{
			Ok(client) => client,
			Err(ZauthError::AuthError(_)) => {
				return Err(ZauthError::AuthError(
					AuthenticationError::Unauthorized(auth.0),
				));
			},
			Err(e) => return Err(e),
		};

	let token = token_store
		.fetch_token(token)
		.await
		.ok_or(ZauthError::from(OAuthError::InvalidGrant(
			"incorrect token".to_string(),
		)))?
		.item;

	if client.id != token.client_id {
		Err(ZauthError::from(OAuthError::InvalidGrant(
			"token was not authorized to this client".to_string(),
		)))
	} else if token.redirect_uri
		!= data_redirect_uri
			.ok_or(ZauthError::from(OAuthError::InvalidRequest))?
	{
		Err(ZauthError::from(OAuthError::InvalidGrant(
			"redirect uri does not match".to_string(),
		)))
	} else {
		let user = User::find(token.user_id, &db).await?;
		let scopes = split_scopes(&token.scope);
		let id_token = if scopes.contains(&"openid".into()) {
			let roles = if scopes.contains(&"roles".into()) {
				Some(
					user.clone()
						.roles_for_client(client.id, &db)
						.await?
						.iter()
						.map(|r| r.clone().name)
						.collect(),
				)
			} else {
				None
			};
			jwt_builder
				.encode_id_token(&client, &user, config, roles, token.nonce)
				.ok()
		} else {
			None
		};

		let session = Session::create_client_session(
			Some(&user),
			&client,
			token.scope,
			config,
			&db,
		)
		.await?;
		Ok(Json(TokenSuccess {
			access_token: session.key.unwrap().clone(),
			token_type: String::from("bearer"),
			id_token,
			expires_in: config.client_session_seconds,
		}))
	}
}

pub async fn client_credentials_grant(
	data: TokenFormData,
	config: &State<Config>,
	jwt_builder: &State<JWTBuilder>,
	db: DbConn,
) -> Result<Json<TokenSuccess>> {
	let client_id = data
		.client_id
		.ok_or(ZauthError::from(OAuthError::InvalidRequest))?;

	let client_secret = data
		.client_secret
		.ok_or(ZauthError::from(OAuthError::InvalidRequest))?;

	let client = match Client::find_and_authenticate(
		client_id.clone(),
		&client_secret,
		&db,
	)
	.await
	{
		Ok(client) => client,
		Err(ZauthError::AuthError(_)) => {
			return Err(ZauthError::AuthError(
				AuthenticationError::Unauthorized(client_id),
			));
		},
		Err(e) => return Err(e),
	};

	let scopes = split_scopes(&data.scope);
	let id_token = if scopes.contains(&"openid".into()) {
		let roles = if scopes.contains(&"roles".into()) {
			Some(
				client
					.clone()
					.roles(&db)
					.await?
					.iter()
					.map(|r| r.clone().name)
					.collect(),
			)
		} else {
			None
		};
		jwt_builder
			.encode_id_token_client(&client, config, roles)
			.ok()
	} else {
		None
	};

	let session =
		Session::create_client_session(None, &client, data.scope, config, &db)
			.await?;
	Ok(Json(TokenSuccess {
		access_token: session.key.unwrap().clone(),
		token_type: String::from("bearer"),
		id_token,
		expires_in: config.client_session_seconds,
	}))
}

#[post("/oauth/token", data = "<form>")]
pub async fn token(
	// from body
	form: Form<TokenFormData>,
	// from headers
	auth: Option<BasicAuthentication>,
	// injected
	config: &State<Config>,
	jwt_builder: &State<JWTBuilder>,
	token_state: &State<TokenStore<UserToken>>,
	db: DbConn,
) -> Result<Json<TokenSuccess>> {
	let data = form.into_inner();

	match data.grant_type.as_str() {
		"authorization_code" => {
			authorization_code_grant(
				auth,
				data,
				config,
				token_state,
				jwt_builder,
				db,
			)
			.await
		},
		"client_credentials" => {
			client_credentials_grant(data, config, jwt_builder, db).await
		},
		_ => Err(ZauthError::from(OAuthError::GrantTypeMismatch)),
	}
}

#[get("/oauth/jwks")]
pub async fn jwks(
	// injected
	jwt_builder: &State<JWTBuilder>,
) -> Json<JwkSet> {
	Json(jwt_builder.jwks.clone())
}
