package main

import (
	"context"
	"database/sql"
	"fmt"
	"slices"
)

func validSQLServerRelationshipsRequest(req request) bool {
	item := req.Object
	req.Object = object{}
	return item.Kind == "table" && validSQLServerIdentifier(item.Schema) && validSQLServerIdentifier(item.Name) && validSQLServerPreviewRequest(&req)
}

// Focal lookup, visibility and the incident edge list are one catalog query.
// LEFT JOIN keeps unavailable mappings distinguishable from a table with no
// relationships, including when catalog visibility filters out a peer.
const sqlServerRelationshipQuery = `WITH focal AS (
	SELECT o.object_id FROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id` + sqlServerUserRelations + sqlServerExactObject +
	` AND DB_ID()>4 AND o.is_external=0` + sqlServerReadableRelation + `
)
SELECT TOP (%d) focal.object_id,
	CONVERT(bit,CASE WHEN HAS_PERMS_BY_NAME(DB_NAME(),'DATABASE','VIEW DEFINITION')=1
	  AND NOT EXISTS (SELECT 1 FROM sys.database_permissions AS p JOIN sys.user_token AS u ON u.principal_id=p.grantee_principal_id
	    WHERE p.state='D' AND p.permission_name IN ('VIEW DEFINITION','VIEW SECURITY DEFINITION','CONTROL')) THEN 1 ELSE 0 END),
	COALESCE(f.object_id,0), COALESCE(k.constraint_column_id,0), m.key_parts, readable.allowed,
	CASE WHEN readable.allowed=1 THEN ss.name END, CASE WHEN readable.allowed=1 THEN src.name END,
	CASE WHEN readable.allowed=1 THEN ds.name END, CASE WHEN readable.allowed=1 THEN dst.name END,
	CASE WHEN readable.allowed=1 THEN f.name END,
	CASE WHEN readable.allowed=1 THEN sc.name END, CASE WHEN readable.allowed=1 THEN dc.name END,
	COALESCE(f.update_referential_action,-1), COALESCE(f.delete_referential_action,-1)
FROM focal
LEFT JOIN sys.foreign_keys AS f ON f.parent_object_id=focal.object_id OR f.referenced_object_id=focal.object_id
LEFT JOIN sys.foreign_key_columns AS k ON k.constraint_object_id=f.object_id
	AND k.parent_object_id=f.parent_object_id AND k.referenced_object_id=f.referenced_object_id
LEFT JOIN sys.tables AS src ON src.object_id=f.parent_object_id AND src.is_ms_shipped=0 AND src.is_external=0
LEFT JOIN sys.schemas AS ss ON ss.schema_id=src.schema_id AND ss.name NOT IN (N'sys',N'INFORMATION_SCHEMA')
LEFT JOIN sys.columns AS sc ON sc.object_id=src.object_id AND sc.column_id=k.parent_column_id AND sc.is_hidden=0
LEFT JOIN sys.tables AS dst ON dst.object_id=f.referenced_object_id AND dst.is_ms_shipped=0 AND dst.is_external=0
LEFT JOIN sys.schemas AS ds ON ds.schema_id=dst.schema_id AND ds.name NOT IN (N'sys',N'INFORMATION_SCHEMA')
LEFT JOIN sys.columns AS dc ON dc.object_id=dst.object_id AND dc.column_id=k.referenced_column_id AND dc.is_hidden=0
OUTER APPLY (SELECT COUNT(*) AS key_parts FROM sys.index_columns AS ic
	WHERE ic.object_id=dst.object_id AND ic.index_id=f.key_index_id AND ic.key_ordinal>0) AS m
CROSS APPLY (VALUES (CONVERT(bit,CASE WHEN sc.column_id IS NOT NULL AND dc.column_id IS NOT NULL
	AND HAS_PERMS_BY_NAME(QUOTENAME(ss.name)+N'.'+QUOTENAME(src.name),'OBJECT','SELECT',QUOTENAME(sc.name),'COLUMN')=1
	AND HAS_PERMS_BY_NAME(QUOTENAME(ds.name)+N'.'+QUOTENAME(dst.name),'OBJECT','SELECT',QUOTENAME(dc.name),'COLUMN')=1
	THEN 1 ELSE 0 END))) AS readable(allowed)
ORDER BY f.object_id,k.constraint_column_id`

type sqlServerRelationshipIdentity struct {
	source, target object
	name           string
	update, delete int
}

type sqlServerRelationshipEdge struct {
	id, parts, count int
	identity         sqlServerRelationshipIdentity
	columns          []catalogColumnPair
	withheld         bool
}

func sqlServerRelationships(ctx context.Context, db queryer, item object) (*catalogSnapshot, error) {
	if item.Kind != "table" || !validSQLServerIdentifier(item.Schema) || !validSQLServerIdentifier(item.Name) {
		return nil, errSQLServerObjectUnavailable
	}
	rows, err := db.QueryContext(ctx, fmt.Sprintf(sqlServerRelationshipQuery, relationshipMappingLimit+1),
		sql.Named("schema", item.Schema), sql.Named("name", item.Name), sql.Named("kind", "U"))
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	snapshot := &catalogSnapshot{Engine: "sqlserver"}
	tables := make(map[object]int)
	addTable := func(item object) int {
		if index, exists := tables[item]; exists {
			return index
		}
		index := len(snapshot.Tables)
		tables[item] = index
		snapshot.Tables = append(snapshot.Tables, catalogTable{Object: item, Columns: []catalogColumn{}, Facets: map[string]string{}, ForeignKeys: []catalogForeignKey{}})
		return index
	}
	addTable(item)
	var edge sqlServerRelationshipEdge
	flush := func() {
		if edge.id == 0 {
			return
		}
		if edge.withheld || edge.count != edge.parts {
			snapshot.RelationshipsLimited = true
			return
		}
		identity := edge.identity
		sourceIndex := addTable(identity.source)
		addTable(identity.target)
		snapshot.Tables[sourceIndex].ForeignKeys = append(snapshot.Tables[sourceIndex].ForeignKeys, catalogForeignKey{
			Name: identity.name, TargetSchema: identity.target.Schema, TargetName: identity.target.Name, Columns: edge.columns,
			OnUpdate: sqlServerRelationshipAction(identity.update), OnDelete: sqlServerRelationshipAction(identity.delete), Match: "NONE",
		})
	}
	rowCount, focalID, metadataBytes := 0, 0, 0
	seenEmpty := false
	for rows.Next() {
		rowCount++
		if rowCount > relationshipMappingLimit {
			return nil, fmt.Errorf("Relationship inspection supports up to %d foreign-key column mappings.", relationshipMappingLimit)
		}
		var currentFocal, id, order, parts, update, deleteAction int
		var complete, readable bool
		var sourceSchema, sourceName, targetSchema, targetName, name, from, to sql.NullString
		if err := rows.Scan(&currentFocal, &complete, &id, &order, &parts, &readable,
			&sourceSchema, &sourceName, &targetSchema, &targetName, &name, &from, &to, &update, &deleteAction); err != nil {
			return nil, err
		}
		if currentFocal <= 0 || focalID != 0 && currentFocal != focalID {
			return nil, errIncompleteRelationship
		}
		focalID = currentFocal
		snapshot.RelationshipsLimited = snapshot.RelationshipsLimited || !complete
		if id == 0 && rowCount == 1 {
			if order != 0 || parts != 0 || readable {
				return nil, errIncompleteRelationship
			}
			seenEmpty = true
			continue // LEFT JOIN placeholder for an accessible table without edges.
		}
		if seenEmpty || id <= 0 || id < edge.id {
			return nil, errIncompleteRelationship
		}
		if id != edge.id {
			flush()
			edge = sqlServerRelationshipEdge{id: id, parts: parts}
		}
		edge.count++
		if !readable || order != edge.count || parts != edge.parts || parts <= 0 || parts > relationshipMappingLimit || order > parts {
			edge.withheld = true
			continue
		}
		for _, field := range []sql.NullString{sourceSchema, sourceName, targetSchema, targetName, name, from, to} {
			if !field.Valid || !validSQLServerIdentifier(field.String) {
				edge.withheld = true
			}
			metadataBytes += len(field.String)
		}
		if metadataBytes > relationshipByteLimit {
			return nil, relationshipSizeError()
		}
		identity := sqlServerRelationshipIdentity{
			source: object{Schema: sourceSchema.String, Name: sourceName.String, Kind: "table"},
			target: object{Schema: targetSchema.String, Name: targetName.String, Kind: "table"},
			name:   name.String, update: update, delete: deleteAction,
		}
		if (identity.source != item && identity.target != item) || sqlServerRelationshipAction(update) == "" || sqlServerRelationshipAction(deleteAction) == "" ||
			len(edge.columns) > 0 && identity != edge.identity || slices.ContainsFunc(edge.columns, func(pair catalogColumnPair) bool {
			return pair.From == from.String || *pair.To == to.String
		}) {
			edge.withheld = true
		}
		if !edge.withheld {
			edge.identity = identity
			edge.columns = append(edge.columns, catalogColumnPair{From: from.String, To: &to.String})
		}
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	if err := rows.Close(); err != nil {
		return nil, err
	}
	if focalID == 0 {
		return nil, errSQLServerObjectUnavailable
	}
	flush()
	return checkedRelationshipSnapshot(snapshot)
}

func sqlServerRelationshipAction(action int) string {
	switch action {
	case 0:
		return "NO ACTION"
	case 1:
		return "CASCADE"
	case 2:
		return "SET NULL"
	case 3:
		return "SET DEFAULT"
	default:
		return ""
	}
}
