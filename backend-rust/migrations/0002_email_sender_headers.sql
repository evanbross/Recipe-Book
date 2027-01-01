-- ai: claude-sonnet-5-6 | 2027-01-01
-- The From header of each recent Gmail message, so the email senders page asks Gmail only
-- about mail it has not seen. Column prefix: snd_. Rows for mail that has left the listing
-- are deleted the next time the page lists it.
CREATE TABLE public.email_sender_headers (
    tenant_id integer NOT NULL REFERENCES public.tenants(id) ON DELETE CASCADE,
    snd_gmail_message_id text NOT NULL,
    snd_from_header text NOT NULL,
    CONSTRAINT email_sender_headers_pkey PRIMARY KEY (tenant_id, snd_gmail_message_id)
);
