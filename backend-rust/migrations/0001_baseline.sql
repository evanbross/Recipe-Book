/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
-- ai: claude-sonnet-5-6 | 2026-12-30
-- The schema as Alembic revision 016 left it (pg_dump of an Alembic-built database).
-- A database already at 016 has this recorded as applied without being run; see src/migrate.rs.

CREATE TABLE public.app_settings (
    key character varying(100) NOT NULL,
    value text NOT NULL,
    tenant_id integer NOT NULL
);

CREATE TABLE public.crawl_pages (
    crp_id integer NOT NULL,
    tenant_id integer NOT NULL,
    crp_site_id integer NOT NULL,
    crp_url text NOT NULL,
    crp_status character varying(20) DEFAULT 'pending'::character varying NOT NULL,
    crp_follows boolean DEFAULT false NOT NULL,
    crp_depth integer DEFAULT 0 NOT NULL,
    crp_attempts integer DEFAULT 0 NOT NULL,
    crp_detail text,
    crp_checked_at timestamp with time zone
);

CREATE SEQUENCE public.crawl_pages_crp_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.crawl_pages_crp_id_seq OWNED BY public.crawl_pages.crp_id;

CREATE TABLE public.crawl_sites (
    crs_id integer NOT NULL,
    tenant_id integer NOT NULL,
    crs_start_url text NOT NULL,
    crs_message text,
    crs_last_run_at timestamp with time zone,
    crs_created_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE SEQUENCE public.crawl_sites_crs_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.crawl_sites_crs_id_seq OWNED BY public.crawl_sites.crs_id;

CREATE TABLE public.email_image_preferences (
    id integer NOT NULL,
    sender_domain character varying(255) NOT NULL,
    url_domain character varying(255),
    preferred_rank integer,
    selection_count integer DEFAULT 0 NOT NULL,
    last_used_at timestamp without time zone NOT NULL,
    tenant_id integer NOT NULL
);

CREATE SEQUENCE public.email_image_preferences_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.email_image_preferences_id_seq OWNED BY public.email_image_preferences.id;

CREATE TABLE public.email_recipe_candidates (
    id integer NOT NULL,
    scanned_email_id integer,
    title text NOT NULL,
    description text,
    ingredients text,
    instructions text,
    servings text,
    prep_time text,
    cook_time text,
    source_sender character varying(255),
    source_subject character varying(500),
    recipe_id integer,
    status character varying(50) DEFAULT 'pending'::character varying NOT NULL,
    created_at timestamp without time zone NOT NULL,
    tenant_id integer NOT NULL,
    web_source_url text,
    web_image_url text,
    web_site_name text,
    erc_notes text,
    erc_photos jsonb DEFAULT '[]'::jsonb NOT NULL
);

CREATE SEQUENCE public.email_recipe_candidates_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.email_recipe_candidates_id_seq OWNED BY public.email_recipe_candidates.id;

CREATE TABLE public.email_tokens (
    id integer NOT NULL,
    token_hash character varying(64) NOT NULL,
    purpose character varying(20) NOT NULL,
    email character varying(320) NOT NULL,
    user_id integer,
    password_hash character varying(255),
    display_name character varying(200),
    created_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    used_at timestamp with time zone
);

CREATE SEQUENCE public.email_tokens_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.email_tokens_id_seq OWNED BY public.email_tokens.id;

CREATE TABLE public.login_attempts (
    id bigint NOT NULL,
    email character varying(320) NOT NULL,
    succeeded boolean NOT NULL,
    created_at timestamp with time zone NOT NULL
);

CREATE SEQUENCE public.login_attempts_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.login_attempts_id_seq OWNED BY public.login_attempts.id;

CREATE TABLE public.password_credentials (
    user_id integer NOT NULL,
    password_hash character varying(255) NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL
);

CREATE TABLE public.recipe_image_candidates (
    id integer NOT NULL,
    recipe_id integer NOT NULL,
    image_url character varying(2048) NOT NULL,
    score integer NOT NULL,
    rank integer NOT NULL,
    selected boolean DEFAULT false NOT NULL,
    sender_domain character varying(255),
    created_at timestamp without time zone NOT NULL,
    tenant_id integer NOT NULL
);

CREATE SEQUENCE public.recipe_image_candidates_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.recipe_image_candidates_id_seq OWNED BY public.recipe_image_candidates.id;

CREATE TABLE public.recipe_photos (
    pho_id integer NOT NULL,
    tenant_id integer NOT NULL,
    pho_recipe_id integer NOT NULL,
    pho_image_key text NOT NULL,
    pho_thumbnail_key text,
    pho_source_url text,
    pho_step integer
);

CREATE SEQUENCE public.recipe_photos_pho_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.recipe_photos_pho_id_seq OWNED BY public.recipe_photos.pho_id;

CREATE TABLE public.recipe_tags (
    recipe_id integer NOT NULL,
    tag_id integer NOT NULL
);

CREATE TABLE public.recipes (
    id integer NOT NULL,
    title text NOT NULL,
    description text,
    ingredients text,
    instructions text,
    servings text,
    prep_time text,
    cook_time text,
    source_url text,
    source_type text NOT NULL,
    image_key text,
    image_url text,
    thumbnail_key text,
    thumbnail_url text,
    search_vector tsvector,
    created_at timestamp without time zone NOT NULL,
    updated_at timestamp without time zone NOT NULL,
    image_pending boolean DEFAULT false NOT NULL,
    tenant_id integer NOT NULL,
    source_originator text,
    notes text
);

CREATE SEQUENCE public.recipes_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.recipes_id_seq OWNED BY public.recipes.id;

CREATE TABLE public.scanned_emails (
    id integer NOT NULL,
    gmail_message_id character varying(100) NOT NULL,
    subject character varying(500),
    sender character varying(255),
    email_date character varying(100),
    scanned_at timestamp without time zone NOT NULL,
    disposition character varying(50) NOT NULL,
    tenant_id integer NOT NULL
);

CREATE SEQUENCE public.scanned_emails_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.scanned_emails_id_seq OWNED BY public.scanned_emails.id;

CREATE TABLE public.source_aliases (
    sal_id integer NOT NULL,
    tenant_id integer NOT NULL,
    sal_alias character varying(100) NOT NULL,
    sal_alias_key text NOT NULL,
    sal_source character varying(100) NOT NULL
);

CREATE SEQUENCE public.source_aliases_sal_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.source_aliases_sal_id_seq OWNED BY public.source_aliases.sal_id;

CREATE TABLE public.system_settings (
    key character varying(100) NOT NULL,
    value text NOT NULL
);

CREATE TABLE public.tag_categories (
    id integer NOT NULL,
    name character varying(100) NOT NULL,
    slug character varying(100) NOT NULL,
    tenant_id integer NOT NULL
);

CREATE SEQUENCE public.tag_categories_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.tag_categories_id_seq OWNED BY public.tag_categories.id;

CREATE TABLE public.tags (
    id integer NOT NULL,
    name character varying(100) NOT NULL,
    slug character varying(100) NOT NULL,
    category_id integer,
    tenant_id integer NOT NULL
);

CREATE SEQUENCE public.tags_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.tags_id_seq OWNED BY public.tags.id;

CREATE TABLE public.tenant_invites (
    id integer NOT NULL,
    tenant_id integer NOT NULL,
    email character varying(320) NOT NULL,
    invited_by_user_id integer,
    created_at timestamp with time zone NOT NULL
);

CREATE SEQUENCE public.tenant_invites_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.tenant_invites_id_seq OWNED BY public.tenant_invites.id;

CREATE TABLE public.tenant_memberships (
    tenant_id integer NOT NULL,
    user_id integer NOT NULL,
    role character varying(20) NOT NULL,
    created_at timestamp without time zone NOT NULL
);

CREATE TABLE public.tenants (
    id integer NOT NULL,
    name character varying(200) NOT NULL,
    slug character varying(100) NOT NULL,
    created_at timestamp without time zone NOT NULL
);

CREATE SEQUENCE public.tenants_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.tenants_id_seq OWNED BY public.tenants.id;

CREATE TABLE public.user_identities (
    id integer NOT NULL,
    user_id integer NOT NULL,
    provider character varying(20) NOT NULL,
    subject character varying(255) NOT NULL,
    email character varying(320) NOT NULL,
    created_at timestamp with time zone NOT NULL
);

CREATE SEQUENCE public.user_identities_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.user_identities_id_seq OWNED BY public.user_identities.id;

CREATE TABLE public.user_sessions (
    id integer NOT NULL,
    token_hash character varying(64) NOT NULL,
    user_id integer NOT NULL,
    tenant_id integer NOT NULL,
    created_at timestamp with time zone NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    auth_method character varying(20) DEFAULT 'google'::character varying NOT NULL,
    authenticated_at timestamp with time zone DEFAULT now() NOT NULL
);

CREATE SEQUENCE public.user_sessions_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.user_sessions_id_seq OWNED BY public.user_sessions.id;

CREATE TABLE public.users (
    id integer NOT NULL,
    email character varying(320) NOT NULL,
    display_name character varying(200),
    created_at timestamp without time zone NOT NULL,
    email_verified_at timestamp with time zone,
    webauthn_user_handle bytea
);

CREATE SEQUENCE public.users_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.users_id_seq OWNED BY public.users.id;

CREATE TABLE public.watched_sites (
    id integer NOT NULL,
    name character varying(255) NOT NULL,
    url character varying(2048) NOT NULL,
    check_every_days integer DEFAULT 7 NOT NULL,
    last_visited_at timestamp without time zone,
    created_at timestamp without time zone DEFAULT now() NOT NULL,
    tenant_id integer NOT NULL
);

CREATE SEQUENCE public.watched_sites_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.watched_sites_id_seq OWNED BY public.watched_sites.id;

CREATE TABLE public.webauthn_credentials (
    id integer NOT NULL,
    user_id integer NOT NULL,
    credential_id bytea NOT NULL,
    public_key bytea NOT NULL,
    sign_count bigint NOT NULL,
    transports jsonb DEFAULT '[]'::jsonb NOT NULL,
    name character varying(100) NOT NULL,
    backed_up boolean NOT NULL,
    created_at timestamp with time zone NOT NULL,
    last_used_at timestamp with time zone
);

CREATE SEQUENCE public.webauthn_credentials_id_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;

ALTER SEQUENCE public.webauthn_credentials_id_seq OWNED BY public.webauthn_credentials.id;

ALTER TABLE ONLY public.crawl_pages ALTER COLUMN crp_id SET DEFAULT nextval('public.crawl_pages_crp_id_seq'::regclass);

ALTER TABLE ONLY public.crawl_sites ALTER COLUMN crs_id SET DEFAULT nextval('public.crawl_sites_crs_id_seq'::regclass);

ALTER TABLE ONLY public.email_image_preferences ALTER COLUMN id SET DEFAULT nextval('public.email_image_preferences_id_seq'::regclass);

ALTER TABLE ONLY public.email_recipe_candidates ALTER COLUMN id SET DEFAULT nextval('public.email_recipe_candidates_id_seq'::regclass);

ALTER TABLE ONLY public.email_tokens ALTER COLUMN id SET DEFAULT nextval('public.email_tokens_id_seq'::regclass);

ALTER TABLE ONLY public.login_attempts ALTER COLUMN id SET DEFAULT nextval('public.login_attempts_id_seq'::regclass);

ALTER TABLE ONLY public.recipe_image_candidates ALTER COLUMN id SET DEFAULT nextval('public.recipe_image_candidates_id_seq'::regclass);

ALTER TABLE ONLY public.recipe_photos ALTER COLUMN pho_id SET DEFAULT nextval('public.recipe_photos_pho_id_seq'::regclass);

ALTER TABLE ONLY public.recipes ALTER COLUMN id SET DEFAULT nextval('public.recipes_id_seq'::regclass);

ALTER TABLE ONLY public.scanned_emails ALTER COLUMN id SET DEFAULT nextval('public.scanned_emails_id_seq'::regclass);

ALTER TABLE ONLY public.source_aliases ALTER COLUMN sal_id SET DEFAULT nextval('public.source_aliases_sal_id_seq'::regclass);

ALTER TABLE ONLY public.tag_categories ALTER COLUMN id SET DEFAULT nextval('public.tag_categories_id_seq'::regclass);

ALTER TABLE ONLY public.tags ALTER COLUMN id SET DEFAULT nextval('public.tags_id_seq'::regclass);

ALTER TABLE ONLY public.tenant_invites ALTER COLUMN id SET DEFAULT nextval('public.tenant_invites_id_seq'::regclass);

ALTER TABLE ONLY public.tenants ALTER COLUMN id SET DEFAULT nextval('public.tenants_id_seq'::regclass);

ALTER TABLE ONLY public.user_identities ALTER COLUMN id SET DEFAULT nextval('public.user_identities_id_seq'::regclass);

ALTER TABLE ONLY public.user_sessions ALTER COLUMN id SET DEFAULT nextval('public.user_sessions_id_seq'::regclass);

ALTER TABLE ONLY public.users ALTER COLUMN id SET DEFAULT nextval('public.users_id_seq'::regclass);

ALTER TABLE ONLY public.watched_sites ALTER COLUMN id SET DEFAULT nextval('public.watched_sites_id_seq'::regclass);

ALTER TABLE ONLY public.webauthn_credentials ALTER COLUMN id SET DEFAULT nextval('public.webauthn_credentials_id_seq'::regclass);

ALTER TABLE ONLY public.app_settings
    ADD CONSTRAINT app_settings_pkey PRIMARY KEY (tenant_id, key);

ALTER TABLE ONLY public.crawl_pages
    ADD CONSTRAINT crawl_pages_pkey PRIMARY KEY (crp_id);

ALTER TABLE ONLY public.crawl_sites
    ADD CONSTRAINT crawl_sites_pkey PRIMARY KEY (crs_id);

ALTER TABLE ONLY public.email_image_preferences
    ADD CONSTRAINT email_image_preferences_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.email_recipe_candidates
    ADD CONSTRAINT email_recipe_candidates_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.email_tokens
    ADD CONSTRAINT email_tokens_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.email_tokens
    ADD CONSTRAINT email_tokens_token_hash_key UNIQUE (token_hash);

ALTER TABLE ONLY public.login_attempts
    ADD CONSTRAINT login_attempts_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.password_credentials
    ADD CONSTRAINT password_credentials_pkey PRIMARY KEY (user_id);

ALTER TABLE ONLY public.recipe_image_candidates
    ADD CONSTRAINT recipe_image_candidates_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.recipe_photos
    ADD CONSTRAINT recipe_photos_pkey PRIMARY KEY (pho_id);

ALTER TABLE ONLY public.recipe_tags
    ADD CONSTRAINT recipe_tags_pkey PRIMARY KEY (recipe_id, tag_id);

ALTER TABLE ONLY public.recipes
    ADD CONSTRAINT recipes_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.scanned_emails
    ADD CONSTRAINT scanned_emails_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.source_aliases
    ADD CONSTRAINT source_aliases_pkey PRIMARY KEY (sal_id);

ALTER TABLE ONLY public.system_settings
    ADD CONSTRAINT system_settings_pkey PRIMARY KEY (key);

ALTER TABLE ONLY public.tag_categories
    ADD CONSTRAINT tag_categories_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.tags
    ADD CONSTRAINT tags_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.tenant_invites
    ADD CONSTRAINT tenant_invites_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.tenant_invites
    ADD CONSTRAINT tenant_invites_tenant_email_key UNIQUE (tenant_id, email);

ALTER TABLE ONLY public.tenant_memberships
    ADD CONSTRAINT tenant_memberships_pkey PRIMARY KEY (tenant_id, user_id);

ALTER TABLE ONLY public.tenants
    ADD CONSTRAINT tenants_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.tenants
    ADD CONSTRAINT tenants_slug_key UNIQUE (slug);

ALTER TABLE ONLY public.crawl_pages
    ADD CONSTRAINT uq_crawl_pages_site_id_url UNIQUE (crp_site_id, crp_url);

ALTER TABLE ONLY public.crawl_sites
    ADD CONSTRAINT uq_crawl_sites_tenant_id_start_url UNIQUE (tenant_id, crs_start_url);

ALTER TABLE ONLY public.email_image_preferences
    ADD CONSTRAINT uq_email_image_preferences_tenant_id_sender_domain UNIQUE (tenant_id, sender_domain);

ALTER TABLE ONLY public.scanned_emails
    ADD CONSTRAINT uq_scanned_emails_tenant_id_gmail_message_id UNIQUE (tenant_id, gmail_message_id);

ALTER TABLE ONLY public.source_aliases
    ADD CONSTRAINT uq_source_aliases_tenant_id_alias_key UNIQUE (tenant_id, sal_alias_key);

ALTER TABLE ONLY public.tag_categories
    ADD CONSTRAINT uq_tag_categories_tenant_id_name UNIQUE (tenant_id, name);

ALTER TABLE ONLY public.tag_categories
    ADD CONSTRAINT uq_tag_categories_tenant_id_slug UNIQUE (tenant_id, slug);

ALTER TABLE ONLY public.tags
    ADD CONSTRAINT uq_tags_tenant_id_category_id_slug UNIQUE NULLS NOT DISTINCT (tenant_id, category_id, slug);

ALTER TABLE ONLY public.user_identities
    ADD CONSTRAINT user_identities_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.user_identities
    ADD CONSTRAINT user_identities_provider_subject_key UNIQUE (provider, subject);

ALTER TABLE ONLY public.user_sessions
    ADD CONSTRAINT user_sessions_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.user_sessions
    ADD CONSTRAINT user_sessions_token_hash_key UNIQUE (token_hash);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_email_key UNIQUE (email);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_webauthn_user_handle_key UNIQUE (webauthn_user_handle);

ALTER TABLE ONLY public.watched_sites
    ADD CONSTRAINT watched_sites_pkey PRIMARY KEY (id);

ALTER TABLE ONLY public.webauthn_credentials
    ADD CONSTRAINT webauthn_credentials_credential_id_key UNIQUE (credential_id);

ALTER TABLE ONLY public.webauthn_credentials
    ADD CONSTRAINT webauthn_credentials_pkey PRIMARY KEY (id);

CREATE INDEX ix_crawl_pages_site_id_status ON public.crawl_pages USING btree (crp_site_id, crp_status);

CREATE INDEX ix_crawl_pages_tenant_id_url ON public.crawl_pages USING btree (tenant_id, crp_url);

CREATE INDEX ix_email_recipe_candidates_tenant_id ON public.email_recipe_candidates USING btree (tenant_id);

CREATE INDEX ix_email_tokens_email ON public.email_tokens USING btree (email);

CREATE INDEX ix_login_attempts_email_created_at ON public.login_attempts USING btree (email, created_at);

CREATE INDEX ix_recipe_image_candidates_recipe_id ON public.recipe_image_candidates USING btree (recipe_id);

CREATE INDEX ix_recipe_image_candidates_tenant_id ON public.recipe_image_candidates USING btree (tenant_id);

CREATE INDEX ix_recipe_photos_recipe ON public.recipe_photos USING btree (tenant_id, pho_recipe_id);

CREATE INDEX ix_recipes_search_vector ON public.recipes USING gin (search_vector);

CREATE INDEX ix_recipes_tenant_id ON public.recipes USING btree (tenant_id);

CREATE INDEX ix_tenant_invites_email ON public.tenant_invites USING btree (email);

CREATE INDEX ix_tenant_memberships_user_id ON public.tenant_memberships USING btree (user_id);

CREATE INDEX ix_user_identities_user_id ON public.user_identities USING btree (user_id);

CREATE INDEX ix_user_sessions_tenant_id ON public.user_sessions USING btree (tenant_id);

CREATE INDEX ix_user_sessions_user_id ON public.user_sessions USING btree (user_id);

CREATE INDEX ix_watched_sites_tenant_id ON public.watched_sites USING btree (tenant_id);

CREATE INDEX ix_webauthn_credentials_user_id ON public.webauthn_credentials USING btree (user_id);

ALTER TABLE ONLY public.app_settings
    ADD CONSTRAINT app_settings_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.crawl_pages
    ADD CONSTRAINT crawl_pages_crp_site_id_fkey FOREIGN KEY (crp_site_id) REFERENCES public.crawl_sites(crs_id) ON DELETE CASCADE;

ALTER TABLE ONLY public.crawl_pages
    ADD CONSTRAINT crawl_pages_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.crawl_sites
    ADD CONSTRAINT crawl_sites_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.email_image_preferences
    ADD CONSTRAINT email_image_preferences_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.email_recipe_candidates
    ADD CONSTRAINT email_recipe_candidates_recipe_id_fkey FOREIGN KEY (recipe_id) REFERENCES public.recipes(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.email_recipe_candidates
    ADD CONSTRAINT email_recipe_candidates_scanned_email_id_fkey FOREIGN KEY (scanned_email_id) REFERENCES public.scanned_emails(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.email_recipe_candidates
    ADD CONSTRAINT email_recipe_candidates_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.email_tokens
    ADD CONSTRAINT email_tokens_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.password_credentials
    ADD CONSTRAINT password_credentials_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.recipe_image_candidates
    ADD CONSTRAINT recipe_image_candidates_recipe_id_fkey FOREIGN KEY (recipe_id) REFERENCES public.recipes(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.recipe_image_candidates
    ADD CONSTRAINT recipe_image_candidates_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.recipe_photos
    ADD CONSTRAINT recipe_photos_pho_recipe_id_fkey FOREIGN KEY (pho_recipe_id) REFERENCES public.recipes(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.recipe_photos
    ADD CONSTRAINT recipe_photos_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.recipe_tags
    ADD CONSTRAINT recipe_tags_recipe_id_fkey FOREIGN KEY (recipe_id) REFERENCES public.recipes(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.recipe_tags
    ADD CONSTRAINT recipe_tags_tag_id_fkey FOREIGN KEY (tag_id) REFERENCES public.tags(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.recipes
    ADD CONSTRAINT recipes_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.scanned_emails
    ADD CONSTRAINT scanned_emails_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.source_aliases
    ADD CONSTRAINT source_aliases_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.tag_categories
    ADD CONSTRAINT tag_categories_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.tags
    ADD CONSTRAINT tags_category_id_fkey FOREIGN KEY (category_id) REFERENCES public.tag_categories(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.tags
    ADD CONSTRAINT tags_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.tenant_invites
    ADD CONSTRAINT tenant_invites_invited_by_user_id_fkey FOREIGN KEY (invited_by_user_id) REFERENCES public.users(id) ON DELETE SET NULL;

ALTER TABLE ONLY public.tenant_invites
    ADD CONSTRAINT tenant_invites_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.tenant_memberships
    ADD CONSTRAINT tenant_memberships_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.tenant_memberships
    ADD CONSTRAINT tenant_memberships_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.user_identities
    ADD CONSTRAINT user_identities_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.user_sessions
    ADD CONSTRAINT user_sessions_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.user_sessions
    ADD CONSTRAINT user_sessions_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.watched_sites
    ADD CONSTRAINT watched_sites_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;

ALTER TABLE ONLY public.webauthn_credentials
    ADD CONSTRAINT webauthn_credentials_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE;

-- The household that allowlisted users join on first sign-in (Alembic migration 007).
INSERT INTO public.tenants (name, slug, created_at) VALUES ('My household', 'default', now() AT TIME ZONE 'UTC');
