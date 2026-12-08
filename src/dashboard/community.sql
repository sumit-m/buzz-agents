-- One community's metrics for the owner's dashboard, as one JSON object.
-- psql -v host=<host> -v agents=<hex,...> -v bots=<hex,...>: this server's
-- agents there and its own bots (the status bot), so members count people
-- and agents count before the relay records their owner. Read-only (the
-- buzz_dashboard role). Windows: the
-- last 30 days ("now") against the 30 before ("before"), UTC days.
set timezone = 'UTC';
with
c as (
  select id from communities
  where lower(host) = lower(:'host') and deleted_at is null and archived_at is null
),
agents as (
  select u.pubkey from users u, c
  where u.community_id = c.id
    and (u.agent_owner_pubkey is not null
         or encode(u.pubkey, 'hex') = any(string_to_array(:'agents', ',')))
),
-- Not people: agents (recorded or this server's) and the server's bots.
machines as (
  select encode(pubkey, 'hex') as pubkey from agents
  union select unnest(string_to_array(:'agents' || ',' || :'bots', ','))
),
msgs as (
  select e.pubkey, e.created_at, e.channel_id, e.content, e.tags,
         (e.pubkey in (select pubkey from agents)) as agent
  from events e, c
  where e.community_id = c.id and e.kind = 9 and e.deleted_at is null
    and e.created_at >= now() - interval '60 days'
),
turns as (
  select e.pubkey, e.created_at from events e, c
  where e.community_id = c.id and e.kind = 44200 and e.deleted_at is null
    and e.created_at >= now() - interval '60 days'
),
failed as (
  select pubkey, created_at from msgs
  where agent and content like '⚠️ I couldn''t process the last request%'
),
-- Images and videos agents posted: each imeta tag's media type.
media as (
  select m.pubkey, m.created_at, substr(t.v, 3) as mime
  from msgs m, jsonb_array_elements(m.tags) im,
       lateral (select v from jsonb_array_elements_text(im) v where v like 'm %' limit 1) t
  where m.agent and im ->> 0 = 'imeta'
),
-- A person's message naming an agent, and the agent's first message after
-- it in the same channel, within an hour.
mentions as (
  select m.created_at, m.channel_id, decode(p.value ->> 1, 'hex') as agent
  from msgs m, jsonb_array_elements(m.tags) p
  where not m.agent and p.value ->> 0 = 'p'
    and decode(p.value ->> 1, 'hex') in (select pubkey from agents)
),
replies as (
  select mn.created_at as asked,
         extract(epoch from (
           select min(r.created_at) - mn.created_at from msgs r
           where r.pubkey = mn.agent and r.channel_id = mn.channel_id
             and r.created_at > mn.created_at
             and r.created_at < mn.created_at + interval '1 hour'
         )) as secs
  from mentions mn
),
days as (
  select generate_series(
    date_trunc('day', now()) - interval '59 days', date_trunc('day', now()), interval '1 day'
  ) as day
),
daily as (
  select d.day,
    (select count(*) from msgs m where not m.agent and date_trunc('day', m.created_at) = d.day) as people,
    (select count(*) from msgs m where m.agent and date_trunc('day', m.created_at) = d.day) as agents,
    (select count(distinct m.pubkey) from msgs m where not m.agent and date_trunc('day', m.created_at) = d.day) as active,
    (select count(*) from turns t where date_trunc('day', t.created_at) = d.day) as turns,
    (select count(*) from failed f where date_trunc('day', f.created_at) = d.day) as failed,
    (select percentile_cont(0.5) within group (order by r.secs) from replies r
      where r.secs is not null and date_trunc('day', r.asked) = d.day) as first_reply
  from days d
),
named_channels as (
  select ch.id, ch.name, ch.channel_type, ch.created_at, ch.archived_at
  from channels ch, c
  where ch.community_id = c.id and ch.deleted_at is null
),
people_names as (
  select u.pubkey, coalesce(nullif(u.display_name, ''), left(encode(u.pubkey, 'hex'), 8)) as name
  from users u, c where u.community_id = c.id
)
select json_build_object(
  'owner', (select rm.pubkey from relay_members rm, c
            where rm.community_id = c.id and rm.role = 'owner' order by rm.updated_at desc limit 1),
  'counts', json_build_object(
    'members', (select json_build_array(count(*), count(*) filter (where rm.created_at >= now() - interval '30 days'))
                from relay_members rm, c where rm.community_id = c.id
                  and lower(rm.pubkey) not in (select pubkey from machines)),
    'agents', (select json_build_array(count(*), count(*) filter (where u.created_at >= now() - interval '30 days'))
               from users u, c where u.community_id = c.id
                 and u.pubkey in (select pubkey from agents) and u.deactivated_at is null),
    'channels', (select json_build_array(count(*), count(*) filter (where created_at >= now() - interval '30 days'))
                 from named_channels where channel_type in ('stream', 'forum') and archived_at is null),
    'repositories', (select json_build_array(count(*), count(*) filter (where g.created_at >= now() - interval '30 days'))
                     from git_repo_names g, c where g.community_id = c.id),
    'invites', (select json_build_array(count(*), count(*) filter (where i.created_at >= now() - interval '30 days'))
                from relay_invites i, c
                where i.community_id = c.id and i.revoked_at is null and i.expires_at > now()
                  and (i.max_uses is null or i.use_count < i.max_uses))
  ),
  'days', (select json_agg(json_build_array(
             extract(epoch from day)::bigint, people, agents, active, turns, failed,
             round(first_reply::numeric, 1)) order by day) from daily),
  'active', json_build_array(
    (select count(distinct pubkey) from msgs where not agent and created_at >= now() - interval '30 days'),
    (select count(distinct pubkey) from msgs where not agent and created_at < now() - interval '30 days')),
  'firstReply', json_build_array(
    (select round(percentile_cont(0.5) within group (order by secs)::numeric, 1) from replies
      where secs is not null and asked >= now() - interval '30 days'),
    (select round(percentile_cont(0.5) within group (order by secs)::numeric, 1) from replies
      where secs is not null and asked < now() - interval '30 days')),
  'heatmap', (select json_agg(json_build_array(dow, slot, n)) from (
      select extract(isodow from created_at)::int as dow,
             (extract(hour from created_at)::int / 2) as slot, count(*) as n
      from msgs where created_at >= now() - interval '30 days' group by 1, 2) h),
  'topMembers', (select json_agg(json_build_array(encode(t.pubkey, 'hex'), coalesce(n.name, left(encode(t.pubkey, 'hex'), 8)), t.now, t.before)) from (
      select pubkey, count(*) filter (where created_at >= now() - interval '30 days') as now,
             count(*) filter (where created_at < now() - interval '30 days') as before
      from msgs where not agent group by pubkey order by 2 desc, 3 desc limit 5) t
      left join people_names n on n.pubkey = t.pubkey),
  'topChannels', (select json_agg(json_build_array(t.channel_id, ch.name, t.now, t.before)) from (
      select channel_id, count(*) filter (where created_at >= now() - interval '30 days') as now,
             count(*) filter (where created_at < now() - interval '30 days') as before
      from msgs m where m.channel_id in (select id from named_channels where channel_type in ('stream', 'forum'))
      group by channel_id order by 2 desc, 3 desc limit 5) t
      join named_channels ch on ch.id = t.channel_id),
  'agentTurns', (select json_agg(json_build_array(encode(a.pubkey, 'hex'), coalesce(n.name, ''),
      (select count(*) from turns t where t.pubkey = a.pubkey and t.created_at >= now() - interval '30 days'),
      (select count(*) from turns t where t.pubkey = a.pubkey and t.created_at < now() - interval '30 days'),
      (select count(*) from failed f where f.pubkey = a.pubkey and f.created_at >= now() - interval '30 days')))
      from agents a left join people_names n on n.pubkey = a.pubkey),
  'agentMedia', (select json_agg(json_build_array(encode(a.pubkey, 'hex'),
      (select count(*) from media x where x.pubkey = a.pubkey and x.mime like 'image/%' and x.created_at >= now() - interval '30 days'),
      (select count(*) from media x where x.pubkey = a.pubkey and x.mime like 'video/%' and x.created_at >= now() - interval '30 days'),
      (select count(*) from media x where x.pubkey = a.pubkey and x.mime like 'image/%' and x.created_at < now() - interval '30 days'),
      (select count(*) from media x where x.pubkey = a.pubkey and x.mime like 'video/%' and x.created_at < now() - interval '30 days')))
      from agents a),
  'mediaByChannel', (select json_agg(json_build_array(t.channel_id, ch.name, t.bytes)) from (
      select channel_id, sum(size) as bytes from (
        select distinct m.channel_id, x.value as sha, s.value::bigint as size
        from events m, c, jsonb_array_elements(m.tags) im,
             lateral (select substr(v, 3) as value from jsonb_array_elements_text(im) v where v like 'x %' limit 1) x,
             lateral (select substr(v, 6) as value from jsonb_array_elements_text(im) v where v ~ '^size [0-9]+$' limit 1) s
        where m.community_id = c.id and m.kind = 9 and m.deleted_at is null and im ->> 0 = 'imeta'
      ) blobs group by channel_id order by 2 desc limit 5) t
      join named_channels ch on ch.id = t.channel_id and ch.channel_type in ('stream', 'forum')),
  'channels', (select json_object_agg(id, name) from named_channels
               where channel_type in ('stream', 'forum') and name is not null),
  'communityId', (select id from c),
  'databaseBytes', pg_database_size(current_database())
);
