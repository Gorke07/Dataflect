//! PostgreSQL catalog SQL of the Go driver, generated from its constants (`catalog.go`, `native_schema.go`,
//! `native_migration.go`, `native_migration_indexes.go`, `schema.go`) so the statements are the same text.
//! Regenerate by dumping those constants from the Go build rather than editing by hand.

/// `postgresNativeSchemaVisible`.
pub const NATIVE_SCHEMA_VISIBLE: &str = r###"left(n.nspname,3) <> 'pg_' AND n.nspname <> 'information_schema'
	AND pg_catalog.has_schema_privilege(n.oid,'USAGE')"###;

/// `postgresVisibleSchema`.
pub const VISIBLE_SCHEMA: &str = r###"c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE')"###;

/// `postgresVisible`.
pub const VISIBLE: &str = r###"c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###;

/// `objectListSource("postgres")`.
pub const OBJECT_LIST_SOURCE: &str = r###"SELECT n.nspname AS object_schema, c.relname AS object_name,
			CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' WHEN 'f' THEN 'foreign table' ELSE 'table' END AS object_kind
			FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			WHERE c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###;

/// `postgresCatalogColumns`.
pub const CATALOG_COLUMNS: &str = r###"SELECT n.nspname,c.relname,a.attname,format_type(a.atttypid,a.atttypmod),
		NOT a.attnotnull,pg_get_expr(d.adbin,d.adrelid),
		COALESCE(CASE WHEN array_position(i.indkey::smallint[],a.attnum)-array_lower(i.indkey::smallint[],1)<i.indnkeyatts
			THEN array_position(i.indkey::smallint[],a.attnum)-array_lower(i.indkey::smallint[],1)+1 END,0),
		jsonb_build_array(a.attgenerated::text,a.attidentity::text,
			CASE WHEN col.oid IS NULL THEN NULL ELSE quote_ident(cn.nspname)||'.'||quote_ident(col.collname) END)::text
		FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
		JOIN pg_attribute a ON a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped
		LEFT JOIN pg_attrdef d ON (d.adrelid,d.adnum)=(c.oid,a.attnum)
		LEFT JOIN pg_index i ON i.indrelid=c.oid AND i.indisprimary
		LEFT JOIN pg_collation col ON col.oid=a.attcollation
		LEFT JOIN pg_namespace cn ON cn.oid=col.collnamespace
		WHERE c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###;

/// `postgresCatalogForeignKeys`.
pub const CATALOG_FOREIGN_KEYS: &str = r###"SELECT n.nspname,c.relname,f.oid::text,f.conname,pn.nspname,p.relname,ca.attname,pa.attname,
		CASE f.confupdtype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END,
		CASE f.confdeltype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END,
		CASE f.confmatchtype WHEN 'f' THEN 'FULL' WHEN 'p' THEN 'PARTIAL' ELSE 'SIMPLE' END
		FROM pg_constraint f
		JOIN pg_class c ON c.oid=f.conrelid
		JOIN pg_namespace n ON n.oid=c.relnamespace
		JOIN pg_class p ON p.oid=f.confrelid
		JOIN pg_namespace pn ON pn.oid=p.relnamespace
		CROSS JOIN LATERAL generate_subscripts(f.conkey,1) k(pos)
		JOIN pg_attribute ca ON ca.attrelid=c.oid AND ca.attnum=f.conkey[k.pos]
		JOIN pg_attribute pa ON pa.attrelid=p.oid AND pa.attnum=f.confkey[k.pos]
		WHERE f.contype='f' AND c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###;

/// `postgresPortableIndexFacets`.
pub const PORTABLE_INDEX_FACETS: &str = r###"SELECT n.nspname,c.relname,'index '||ix.relname,
	pg_catalog.jsonb_build_array(am.amname,i.indisunique,i.indisprimary,i.indisexclusion,
		i.indimmediate,i.indisclustered,i.indisvalid,i.indisready,i.indislive,i.indisreplident,
		i.indnkeyatts,pg_catalog.to_jsonb(i)->>'indnullsnotdistinct',
		ix.reloptions,ts.spcname,pg_catalog.pg_get_expr(i.indpred,i.indrelid,false),
		pg_catalog.obj_description(ix.oid,'pg_class'),
		ARRAY(SELECT pg_catalog.pg_get_indexdef(i.indexrelid,keypart,false)
			FROM pg_catalog.generate_series(1,i.indnatts::int) AS keypart ORDER BY keypart))::text
	FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_index i ON i.indrelid=c.oid JOIN pg_catalog.pg_class ix ON ix.oid=i.indexrelid
	JOIN pg_catalog.pg_am am ON am.oid=ix.relam
	LEFT JOIN pg_catalog.pg_tablespace ts ON ts.oid=ix.reltablespace
	WHERE c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###;

/// `postgresMigrationIndexes`.
pub const MIGRATION_INDEXES: &str = r###"SELECT c.relname,ix.relname,keys.columns
	FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_index i ON i.indrelid=c.oid
	JOIN pg_catalog.pg_class ix ON ix.oid=i.indexrelid AND ix.relnamespace=c.relnamespace
	JOIN pg_catalog.pg_am am ON am.oid=ix.relam AND am.amname='btree'
	JOIN LATERAL (
		SELECT count(*) AS matched,count(DISTINCT a.attnum) AS distinct_keys,
			pg_catalog.json_agg(a.attname ORDER BY k.pos)::text AS columns
		FROM pg_catalog.unnest(i.indkey) WITH ORDINALITY AS k(attnum,pos)
		JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=k.attnum
		JOIN pg_catalog.pg_attribute ia ON ia.attrelid=ix.oid AND ia.attnum=k.pos
		JOIN pg_catalog.pg_opclass op ON op.oid=i.indclass[(k.pos-1)::int]
		JOIN pg_catalog.pg_namespace opn ON opn.oid=op.opcnamespace
		WHERE a.attnum>0 AND NOT a.attisdropped AND a.attislocal
			AND op.opcmethod=ix.relam AND op.opcdefault AND op.opcintype=a.atttypid
			AND opn.nspname='pg_catalog' AND op.oid<16384
			AND i.indoption[(k.pos-1)::int]=0 AND i.indcollation[(k.pos-1)::int]=a.attcollation
			AND COALESCE(ia.attstattarget,-1)=-1
			AND NOT EXISTS (SELECT 1 FROM pg_catalog.unnest(ia.attoptions) AS setting
				WHERE pg_catalog.split_part(setting,'=',1)<>'pg_attver')
			AND pg_catalog.col_description(ix.oid,ia.attnum::int) IS NULL
	) AS keys ON keys.matched=i.indnkeyatts AND keys.distinct_keys=i.indnkeyatts
	WHERE n.nspname::text COLLATE pg_catalog."C"=$1 AND c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')
		AND c.relkind='r' AND ix.relkind='i' AND ix.relpersistence='p' AND NOT ix.relispartition
		AND NOT i.indisunique AND NOT i.indisprimary AND NOT i.indisexclusion AND i.indimmediate
		AND i.indisvalid AND i.indisready AND i.indislive
		AND NOT i.indisclustered AND NOT i.indisreplident
		AND i.indnkeyatts>0 AND i.indnkeyatts=i.indnatts
		AND i.indexprs IS NULL AND i.indpred IS NULL
		AND ix.reltablespace=0 AND ix.reloptions IS NULL
		AND pg_catalog.obj_description(ix.oid,'pg_class') IS NULL
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint co WHERE co.conindid=ix.oid)
	ORDER BY c.relname::text COLLATE pg_catalog."C",ix.relname::text COLLATE pg_catalog."C" LIMIT 25001"###;

/// `postgresAppendProofs`.
pub const APPEND_PROOFS: &str = r###"SELECT c.relname,
	pg_catalog.jsonb_build_array(c.reloptions,ts.spcname,pg_catalog.obj_description(c.oid,'pg_class'))::text,
	a.attname,
	pg_catalog.jsonb_build_array(a.attstorage::text,pg_catalog.to_jsonb(a)->>'attcompression',
		COALESCE(a.attstattarget,-1),column_options.settings,a.attfdwoptions,a.attacl,a.attislocal,a.attinhcount,
		pg_catalog.col_description(c.oid,a.attnum::int))::text,
	CASE WHEN a.attndims=0 AND a.attidentity='' AND a.attgenerated='' AND a.attcollation=0
		AND a.attstorage=t.typstorage AND COALESCE(pg_catalog.to_jsonb(a)->>'attcompression','')=''
		AND COALESCE(a.attstattarget,-1)=-1 AND pg_catalog.cardinality(column_options.settings)=0 AND a.attfdwoptions IS NULL
		AND a.attacl IS NULL AND a.attislocal AND a.attinhcount=0
		AND pg_catalog.col_description(c.oid,a.attnum::int) IS NULL
		AND tn.nspname='pg_catalog' AND t.typtype='b'
		THEN CASE WHEN a.attnotnull AND a.atthasdef AND a.atttypmod=-1
			AND (not_null.count=1 AND not_null.name IS NOT NULL OR
				not_null.count=0 AND pg_catalog.current_setting('server_version_num')::int<180000)
			THEN CASE a.atttypid WHEN 21 THEN 'pg_smallint' WHEN 23 THEN 'pg_integer' WHEN 20 THEN 'pg_bigint' END
		WHEN NOT a.attnotnull AND NOT a.atthasdef AND NOT a.atthasmissing THEN CASE
			WHEN t.typname='numeric' AND a.atttypmod>=4
				AND ((a.atttypmod-4)>>16) BETWEEN 1 AND 1000
				AND ((a.atttypmod-4)&65535)<=((a.atttypmod-4)>>16) THEN 'pg_numeric'
			WHEN t.typname='timestamp' AND (a.atttypmod=-1 OR a.atttypmod BETWEEN 0 AND 6) THEN 'pg_timestamp'
			WHEN t.typname='timestamptz' AND (a.atttypmod=-1 OR a.atttypmod BETWEEN 0 AND 6) THEN 'pg_timestamptz'
			WHEN a.atttypmod=-1 THEN CASE t.typname WHEN 'bool' THEN 'pg_boolean' WHEN 'int2' THEN 'pg_smallint'
				WHEN 'int4' THEN 'pg_integer' WHEN 'int8' THEN 'pg_bigint' WHEN 'float4' THEN 'pg_real'
				WHEN 'float8' THEN 'pg_double_precision' WHEN 'bytea' THEN 'pg_bytea'
				WHEN 'date' THEN 'pg_date' WHEN 'uuid' THEN 'pg_uuid' WHEN 'json' THEN 'pg_json'
				WHEN 'jsonb' THEN 'pg_jsonb' END END END END,
	pg_catalog.pg_get_expr(d.adbin,d.adrelid),not_null.name
	FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_am am ON am.oid=c.relam
	LEFT JOIN pg_catalog.pg_tablespace ts ON ts.oid=c.reltablespace
	LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped
	LEFT JOIN pg_catalog.pg_type t ON t.oid=a.atttypid
	LEFT JOIN pg_catalog.pg_namespace tn ON tn.oid=t.typnamespace
	LEFT JOIN pg_catalog.pg_attrdef d ON (d.adrelid,d.adnum)=(c.oid,a.attnum) AND a.attnotnull
	LEFT JOIN LATERAL (
		SELECT count(*) AS count, max(nn.conname::text) FILTER (
			WHERE nn.conname::text COLLATE pg_catalog."C"=c.relname||'_'||a.attname||'_not_null'
			AND nn.conislocal AND nn.coninhcount=0 AND nn.conparentid=0
			AND NOT nn.connoinherit AND NOT nn.condeferrable AND NOT nn.condeferred AND nn.convalidated
			AND COALESCE(pg_catalog.to_jsonb(nn)->>'conenforced','true')='true'
			AND pg_catalog.obj_description(nn.oid,'pg_constraint') IS NULL
		) AS name
		FROM pg_catalog.pg_constraint nn
		WHERE d.oid IS NOT NULL AND nn.conrelid=c.oid AND nn.contype='n' AND nn.conkey=ARRAY[a.attnum]
	) AS not_null ON true
	CROSS JOIN LATERAL (SELECT ARRAY(
		SELECT setting FROM pg_catalog.unnest(a.attoptions) AS setting
		WHERE pg_catalog.split_part(setting,'=',1)<>'pg_attver' ORDER BY setting
	) AS settings) AS column_options
	WHERE n.nspname::text COLLATE "C"=$1 AND c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')
		AND c.relkind='r' AND c.relpersistence='p' AND am.amname='heap'
		AND c.reloftype=0 AND NOT c.relispartition AND NOT c.relrowsecurity AND NOT c.relforcerowsecurity
		AND c.relreplident='d'
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhrelid=c.oid OR i.inhparent=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_rewrite r WHERE r.ev_class=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_policy p WHERE p.polrelid=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger t WHERE t.tgrelid=c.oid AND NOT t.tgisinternal)
	ORDER BY c.relname,a.attnum LIMIT 25001"###;

/// `postgresCatalog.facets`: object definitions, constraints, indexes and triggers.
pub const FACETS: [&str; 4] = [
    r###"SELECT n.nspname,c.relname,'object definition',
			CASE WHEN c.relkind IN ('v','m') THEN pg_get_viewdef(c.oid,false)
			ELSE jsonb_build_array(pg_get_partkeydef(c.oid),pg_get_expr(c.relpartbound,c.oid),c.relpersistence::text)::text END
			FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###,
    r###"SELECT n.nspname,c.relname,'constraint '||con.conname,pg_get_constraintdef(con.oid,false)
			FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_constraint con ON con.conrelid=c.oid WHERE c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###,
    r###"SELECT n.nspname,c.relname,'index '||ix.relname,pg_get_indexdef(i.indexrelid)
			FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_index i ON i.indrelid=c.oid JOIN pg_class ix ON ix.oid=i.indexrelid WHERE c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###,
    r###"SELECT n.nspname,c.relname,'trigger '||t.tgname, concat(t.tgenabled::text, ':', pg_get_triggerdef(t.oid,false))
			FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_trigger t ON t.tgrelid=c.oid AND NOT t.tgisinternal WHERE c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')"###,
];

/// `postgresConstraints`: the constraints of a relation, without a limit.
pub const CONSTRAINTS: &str = r###"SELECT k.conname,
    CASE k.contype WHEN 'p' THEN 'Primary key' WHEN 'u' THEN 'Unique'
      WHEN 'f' THEN 'Foreign key' WHEN 'c' THEN 'Check'
      WHEN 'x' THEN 'Exclusion' WHEN 'n' THEN 'Not null' END,
    pg_catalog.left(pg_catalog.pg_get_constraintdef(k.oid),4097)
  FROM pg_catalog.pg_constraint AS k
  JOIN pg_catalog.pg_class AS c ON c.oid=k.conrelid
  JOIN pg_catalog.pg_namespace AS n ON n.oid=c.relnamespace
  WHERE k.contype IN ('p','u','f','c','x','n') AND n.nspname=$1 AND c.relname=$2
  ORDER BY k.conname COLLATE pg_catalog."C", k.contype, k.oid"###;

/// `postgresStructureColumns`: the columns of a relation for its structure, with the limit.
pub const STRUCTURE_COLUMNS: &str = r###"SELECT a.attname, pg_catalog.format_type(a.atttypid,a.atttypmod), NOT a.attnotnull,
    pg_catalog.left(pg_catalog.pg_get_expr(d.adbin,d.adrelid),4097),
    COALESCE(CASE WHEN pg_catalog.array_position(i.indkey::smallint[],a.attnum)-pg_catalog.array_lower(i.indkey::smallint[],1)<i.indnkeyatts
       THEN pg_catalog.array_position(i.indkey::smallint[],a.attnum)-pg_catalog.array_lower(i.indkey::smallint[],1)+1 END,0),
    a.attidentity<>'', a.attgenerated<>''
  FROM pg_catalog.pg_attribute a
  JOIN pg_catalog.pg_class c ON a.attrelid=c.oid
  JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
  LEFT JOIN pg_catalog.pg_attrdef d ON (d.adrelid,d.adnum)=(a.attrelid,a.attnum)
  LEFT JOIN pg_catalog.pg_index i ON i.indrelid=c.oid AND i.indisprimary
  WHERE n.nspname=$1 AND c.relname=$2 AND a.attnum>0 AND NOT a.attisdropped
  ORDER BY a.attnum LIMIT 201"###;

/// `postgresStructureIndexes`: the index parts of a relation for its structure, with the limit.
pub const STRUCTURE_INDEXES: &str = r###"SELECT "Index", "Type", "Method", "Position", pg_catalog.left("Key part",4097), "Details",
    pg_catalog.left(pg_catalog.pg_get_expr(i.indpred,i.indrelid,true),4097)
  FROM (SELECT idx.relname AS "Index",
    CASE WHEN i.indisprimary THEN 'Primary' WHEN i.indisexclusion THEN 'Exclusion'
         WHEN i.indisunique THEN 'Unique' ELSE 'Index' END AS "Type",
    am.amname AS "Method", p.position AS "Position",
    pg_catalog.pg_get_indexdef(i.indexrelid, p.position, TRUE) AS "Key part",
    pg_catalog.concat_ws(', ',
      CASE WHEN p.position > i.indnkeyatts THEN 'Included column' END,
      CASE WHEN i.indkey[p.position - 1] = 0 THEN 'Expression' END,
      CASE WHEN pg_catalog.pg_index_column_has_property(i.indexrelid,p.position,'desc') THEN 'Descending'
           WHEN pg_catalog.pg_index_column_has_property(i.indexrelid,p.position,'asc') THEN 'Ascending' END,
      CASE WHEN pg_catalog.pg_index_column_has_property(i.indexrelid,p.position,'nulls_first') THEN 'NULLs first'
           WHEN pg_catalog.pg_index_column_has_property(i.indexrelid,p.position,'nulls_last') THEN 'NULLs last' END,
      CASE WHEN i.indpred IS NOT NULL THEN 'Partial' END,
      CASE WHEN NOT i.indisvalid THEN 'Invalid' END,
      CASE WHEN NOT i.indisready THEN 'Not ready' END) AS "Details"
  FROM pg_catalog.pg_index AS i
  JOIN pg_catalog.pg_class AS c ON c.oid = i.indrelid
  JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
  JOIN pg_catalog.pg_class AS idx ON idx.oid = i.indexrelid
  JOIN pg_catalog.pg_am AS am ON am.oid = idx.relam
  CROSS JOIN LATERAL pg_catalog.generate_series(1, i.indnatts) AS p(position)
  WHERE n.nspname = $1 AND c.relname = $2
  ORDER BY i.indisprimary DESC, idx.relname COLLATE pg_catalog."C", p.position LIMIT 201) AS parts
  JOIN pg_catalog.pg_namespace n ON n.nspname=$1
  JOIN pg_catalog.pg_class idx ON idx.relnamespace=n.oid AND idx.relname=parts."Index"
  JOIN pg_catalog.pg_index i ON i.indexrelid=idx.oid
  ORDER BY ("Type"='Primary') DESC, "Index" COLLATE pg_catalog."C", "Position""###;

/// `postgresRelationships`: the foreign-key column mappings from and to a relation, without a limit.
pub const RELATIONSHIPS: &str = r###"SELECT n.nspname,c.relname,'table',f.oid::text,f.conname,pn.nspname,p.relname,ca.attname,pa.attname,
	CASE f.confupdtype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END,
	CASE f.confdeltype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END,
	CASE f.confmatchtype WHEN 'f' THEN 'FULL' WHEN 'p' THEN 'PARTIAL' ELSE 'SIMPLE' END,
	'table',k.pos
	FROM pg_catalog.pg_constraint f
	JOIN pg_catalog.pg_class c ON c.oid=f.conrelid
	JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_class p ON p.oid=f.confrelid
	JOIN pg_catalog.pg_namespace pn ON pn.oid=p.relnamespace
	CROSS JOIN LATERAL pg_catalog.generate_subscripts(f.conkey,1) k(pos)
	JOIN pg_catalog.pg_attribute ca ON ca.attrelid=c.oid AND ca.attnum=f.conkey[k.pos]
	JOIN pg_catalog.pg_attribute pa ON pa.attrelid=p.oid AND pa.attnum=f.confkey[k.pos]
	WHERE f.contype='f' AND c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE') AND has_table_privilege(c.oid, 'SELECT')
		AND p.relkind IN ('r','p') AND left(pn.nspname,3)<>'pg_' AND pn.nspname<>'information_schema'
		AND has_schema_privilege(pn.oid,'USAGE') AND has_table_privilege(p.oid,'SELECT')
		AND ((n.nspname=$1 AND c.relname=$2) OR (pn.nspname=$1 AND p.relname=$2))
	ORDER BY n.nspname,c.relname,f.conname,f.oid,k.pos"###;

/// The client sessions of the same login in the same database (`session-activity`), with the limit.
pub const SESSION_ACTIVITY: &str = r###"SELECT
    a.pid AS "Session ID", a.state AS "State",
    CASE WHEN a.state_change IS NOT NULL THEN
      GREATEST(0, floor(EXTRACT(EPOCH FROM (pg_catalog.statement_timestamp() - a.state_change))))::bigint
    END AS "State age (s)",
    CASE WHEN a.wait_event IS NOT NULL THEN a.wait_event_type || ': ' || a.wait_event END AS "Wait / stage"
  FROM pg_catalog.pg_stat_activity AS a
  WHERE a.datid = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database())
    AND a.usesysid = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = SESSION_USER)
    AND a.pid <> pg_catalog.pg_backend_pid()
    AND a.backend_type = 'client backend'
  ORDER BY CASE
      WHEN a.state = 'active' THEN 0
      WHEN a.state IN ('idle in transaction', 'idle in transaction (aborted)') THEN 1
      ELSE 2
    END, a.state_change ASC NULLS LAST, a.pid LIMIT 101"###;

/// `native-postgres-session-activity`: the sessions with the ones blocking each, with the limit.
pub const SESSION_ACTIVITY_BLOCKERS: &str = r###"SELECT
    a.pid AS "Session ID", a.state AS "State",
    CASE WHEN a.state_change IS NOT NULL THEN
      GREATEST(0, floor(EXTRACT(EPOCH FROM (pg_catalog.statement_timestamp() - a.state_change))))::bigint
    END AS "State age (s)",
    CASE WHEN a.wait_event IS NOT NULL THEN a.wait_event_type || ': ' || a.wait_event END AS "Wait / stage", CASE WHEN a.wait_event_type = 'Lock' THEN (
    SELECT pg_catalog.string_agg(b.pid::text, ', ' ORDER BY b.pid)
    FROM (SELECT DISTINCT pg_catalog.unnest(pg_catalog.pg_blocking_pids(a.pid)) AS pid) AS locks
    JOIN pg_catalog.pg_stat_activity AS b ON b.pid = locks.pid
    WHERE b.datid = a.datid AND b.usesysid = a.usesysid
      AND b.backend_type = 'client backend'
  ) END AS "Blocking sessions"
  FROM pg_catalog.pg_stat_activity AS a
  WHERE a.datid = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database())
    AND a.usesysid = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = SESSION_USER)
    AND a.pid <> pg_catalog.pg_backend_pid()
    AND a.backend_type = 'client backend'
  ORDER BY CASE
      WHEN a.state = 'active' THEN 0
      WHEN a.state IN ('idle in transaction', 'idle in transaction (aborted)') THEN 1
      ELSE 2
    END, a.state_change ASC NULLS LAST, a.pid LIMIT 101"###;
