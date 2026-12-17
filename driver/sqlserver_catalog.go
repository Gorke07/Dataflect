package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"maps"
	"slices"
	"strconv"
	"strings"
	"unicode/utf16"
	"unicode/utf8"
)

const sqlServerRelationJoin = ` FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id`
const sqlServerLocalTableJoin = `FROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id`

const sqlServerUserRelations = ` WHERE o.type IN ('U','V') AND o.is_ms_shipped=0
	AND s.name NOT IN (N'sys',N'INFORMATION_SCHEMA')`

const sqlServerSelectPermission = `HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','SELECT',QUOTENAME(c.name),'COLUMN')=1`

const sqlServerReadableStoredColumn = `c.is_hidden=0 AND c.is_computed=0 AND ` + sqlServerSelectPermission

const sqlServerOrdinaryTable = ` AND DB_ID()>4 AND o.is_external=0 AND o.is_filetable=0 AND o.is_memory_optimized=0 AND o.temporal_type=0` +
	` AND NOT EXISTS (SELECT 1 FROM sys.security_predicates AS p JOIN sys.security_policies AS pol ON p.object_id=pol.object_id
		WHERE p.target_object_id=o.object_id AND p.predicate_type=0 AND pol.is_enabled=1)`

const sqlServerReadableRelation = ` AND EXISTS (
	SELECT 1 FROM sys.columns AS c WHERE c.object_id=o.object_id AND c.is_hidden=0
	AND ` + sqlServerSelectPermission + `)`

const sqlServerExactObject = ` AND CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)
	AND CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name)
	AND o.type=@kind`

var errSQLServerObjectUnavailable = errors.New("The selected SQL Server object is no longer available.")
var errSQLServerUnorderedPage = errors.New("This SQL Server object needs a readable primary key for multiple pages.")

func dispatchSQLServerRead(ctx context.Context, db queryer, req *request) (response, error) {
	switch req.Operation {
	case "search-objects":
		if req.ObjectSearch.After != nil || req.ObjectSearch.Schema != nil || req.ObjectSearch.Query == "" || len(req.ObjectSearch.Query) > objectSearchQueryLimit || strings.ContainsRune(req.ObjectSearch.Query, 0) {
			return response{}, errSQLServerRequest
		}
		statement := fmt.Sprintf("SELECT TOP (%d) s.name,o.name,CASE WHEN o.type='V' THEN 'view' ELSE 'table' END", objectSearchPageSize+1) +
			sqlServerRelationJoin + sqlServerUserRelations + sqlServerReadableRelation +
			" AND CHARINDEX(LOWER(@term) COLLATE Latin1_General_100_BIN2, LOWER(s.name+N'.'+o.name) COLLATE Latin1_General_100_BIN2)>0 ORDER BY CONVERT(varbinary(256),s.name),CONVERT(varbinary(256),o.name)"
		objects, more, err := sqlServerObjectRows(ctx, db, statement, objectSearchPageSize, sql.Named("term", req.ObjectSearch.Query))
		return response{Objects: objects, MoreObjects: more}, err
	case "lookup-object":
		objects, err := lookupObject(ctx, db, req.Source.Engine, req.Object)
		return response{Objects: objects}, err
	case "objects":
		objects, more, err := sqlServerObjects(ctx, db)
		return response{Objects: objects, MoreObjects: more}, err
	case "native-schema-names":
		names, err := sqlServerSchemaNames(ctx, db)
		return response{SchemaNames: &names}, err
	case "sql-catalog":
		catalog, err := sqlServerCompletion(ctx, db, req.Object)
		return response{SQLCatalog: catalog}, err
	case "open-object":
		grid, err := sqlServerBrowse(ctx, db, req)
		return response{Grid: grid}, err
	case "relation-structure":
		structure, err := sqlServerStructure(ctx, db, req.Object)
		return response{Structure: structure}, err
	case "object-relationships":
		snapshot, err := sqlServerRelationships(ctx, db, req.Object)
		return response{Snapshot: snapshot}, err
	default:
		return response{}, errors.New("Unsupported SQL Server read operation.")
	}
}

func sqlServerObjects(ctx context.Context, db queryer) ([]object, bool, error) {
	statement := fmt.Sprintf(`SELECT TOP (%d) s.name,o.name,CASE WHEN o.type='V' THEN 'view' ELSE 'table' END`, objectLimit+1) +
		sqlServerRelationJoin + sqlServerUserRelations + sqlServerReadableRelation + ` ORDER BY CONVERT(varbinary(256),s.name),CONVERT(varbinary(256),o.name),o.object_id`
	return sqlServerObjectRows(ctx, db, statement, objectLimit)
}
func sqlServerObjectRows(ctx context.Context, db queryer, statement string, limit int, args ...any) ([]object, bool, error) {
	rows, err := db.QueryContext(ctx, statement, args...)
	if err != nil {
		return nil, false, err
	}
	defer rows.Close()
	objects := make([]object, 0)
	more := false
	for rows.Next() {
		if len(objects) == limit {
			more = true
			break
		}
		var item object
		if err := rows.Scan(&item.Schema, &item.Name, &item.Kind); err != nil {
			return nil, false, err
		}
		if !validSQLServerIdentifier(item.Schema) || !validSQLServerIdentifier(item.Name) {
			return nil, false, errors.New("The visible SQL Server relations include unsupported identifiers.")
		}
		objects = append(objects, item)
	}
	return objects, more, rows.Err()
}

func sqlServerSchemaNames(ctx context.Context, db queryer) ([]string, error) {
	statement := fmt.Sprintf(`SELECT TOP (%d) q.name FROM (SELECT DISTINCT s.name`, objectLimit+1) +
		sqlServerRelationJoin + sqlServerUserRelations + sqlServerReadableRelation + `) AS q ORDER BY CONVERT(varbinary(256),q.name)`
	rows, err := db.QueryContext(ctx, statement)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	names := make([]string, 0)
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			return nil, err
		}
		if len(names) == objectLimit || !validSQLServerIdentifier(name) {
			return nil, errors.New("The visible SQL Server namespaces exceed the schema inspection limits.")
		}
		names = append(names, name)
	}
	slices.Sort(names)
	return names, rows.Err()
}

func sqlServerCompletion(ctx context.Context, db queryer, priority object) (*sqlCatalog, error) {
	if !validSQLServerIdentifier(priority.Schema) || !validSQLServerIdentifier(priority.Name) {
		priority = object{}
	}
	statement := fmt.Sprintf(`SELECT TOP (%d) s.name,o.name,c.name,CAST(0 AS bit) `, sqlCatalogColumnLimit+1) +
		sqlServerLocalTableJoin + ` JOIN sys.columns AS c ON c.object_id=o.object_id` + sqlServerUserRelations + sqlServerOrdinaryTable +
		` AND ` + sqlServerReadableStoredColumn + sqlServerProjectableColumn +
		` ORDER BY CASE WHEN CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)
		AND CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name) THEN 0 ELSE 1 END,
		c.column_id,CONVERT(varbinary(256),s.name),CONVERT(varbinary(256),o.name),o.object_id`
	rows, err := db.QueryContext(ctx, statement, sql.Named("schema", priority.Schema), sql.Named("name", priority.Name))
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	return collectSQLCatalog(rows)
}

type sqlServerColumn struct {
	name      string
	typeID    int
	precision int
	scale     int
	key       int
	readable  bool
}

func sqlServerBrowse(ctx context.Context, db queryer, req *request) (*grid, error) {
	settings := remoteBrowse{}
	if req.Browse != nil {
		settings = *req.Browse
	}
	if req.Page != 0 || req.Filters != nil || req.Sorts != nil || settings.Page < 0 || settings.Page > maxBrowsePage ||
		len(settings.Filters) > dataFilterLimit || len(settings.Sorts) > dataSortLimit {
		return nil, errors.New("Invalid SQL Server browse settings.")
	}
	item := req.Object
	if !validSQLServerIdentifier(item.Schema) || !validSQLServerIdentifier(item.Name) || item.Kind != "table" && item.Kind != "view" {
		return nil, errSQLServerObjectUnavailable
	}
	columns, err := sqlServerBrowseColumns(ctx, db, item)
	if err != nil {
		return nil, err
	}
	statement, args, hidden, keyed, err := sqlServerPageQuery(item, columns, settings)
	if err != nil {
		return nil, err
	}
	result, err := readEngineGrid(ctx, db, "sqlserver", pageSize, statement, args...)
	if err != nil {
		return nil, err
	}
	if !keyed && result.MoreRows {
		return nil, errSQLServerUnorderedPage
	}
	result.HiddenColumns += hidden
	return result, nil
}

func sqlServerBrowseColumns(ctx context.Context, db queryer, item object) ([]sqlServerColumn, error) {
	const what = `SELECT TOP (4097) c.name,c.system_type_id,c.precision,c.scale,COALESCE(k.key_ordinal,0),
		CAST(CASE WHEN ` + sqlServerReadableStoredColumn + ` THEN 1 ELSE 0 END AS bit)`
	const joins = ` JOIN sys.columns AS c ON c.object_id=o.object_id
		LEFT JOIN sys.indexes AS i ON i.object_id=o.object_id AND i.is_primary_key=1 AND i.is_disabled=0 AND i.is_hypothetical=0
		LEFT JOIN sys.index_columns AS k ON k.object_id=i.object_id AND k.index_id=i.index_id
		  AND k.column_id=c.column_id AND k.key_ordinal>0`
	statement := what + sqlServerRelationJoin + joins + sqlServerUserRelations +
		sqlServerExactObject + ` ORDER BY c.column_id`
	kind := "U"
	if item.Kind == "view" {
		kind = "V"
	}
	rows, err := db.QueryContext(ctx, statement, sql.Named("schema", item.Schema), sql.Named("name", item.Name), sql.Named("kind", kind))
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	columns := make([]sqlServerColumn, 0)
	for rows.Next() {
		if len(columns) == 4096 {
			return nil, errors.New("The SQL Server object has too many columns to preview.")
		}
		var column sqlServerColumn
		if err := rows.Scan(&column.name, &column.typeID, &column.precision, &column.scale, &column.key, &column.readable); err != nil {
			return nil, err
		}
		columns = append(columns, column)
	}
	return columns, rows.Err()
}

func sqlServerPageQuery(item object, columns []sqlServerColumn, settings remoteBrowse) (string, []any, int, bool, error) {
	known := make(map[string]int)
	keys := make(map[int]string)
	var selection, predicates, order []string
	var searchable []string
	var args []any
	hidden := 0
	for _, column := range columns {
		var projection string
		if column.readable && validSQLServerIdentifier(column.name) {
			projection = sqlServerProjection(column)
		}
		if column.key > 0 {
			keys[column.key] = ""
			if projection != "" {
				keys[column.key] = column.name
			}
		}
		if projection == "" {
			if column.readable {
				hidden++
			}
			continue
		}
		known[column.name] = column.typeID
		if !sqlServerBinary(column.typeID) {
			searchable = append(searchable, column.name)
		}
		if len(selection) == columnLimit {
			hidden++
			continue
		}
		selection = append(selection, projection)
	}
	if len(selection) == 0 {
		return "", nil, 0, false, errSQLServerObjectUnavailable
	}
	keyed := len(keys) > 0
	for ordinal := 1; ordinal <= len(keys); ordinal++ {
		if keys[ordinal] == "" {
			keyed = false
			break
		}
	}
	if !keyed && settings.Page != 0 {
		return "", nil, 0, false, errSQLServerUnorderedPage
	}
	for index, filter := range settings.Filters {
		typeID, exists := known[filter.Column]
		if !exists || sqlServerBinary(typeID) || len(filter.Value) == 0 || len(filter.Value) > dataFilterTermLimit ||
			!utf8.ValidString(filter.Value) || strings.ContainsRune(filter.Value, 0) {
			return "", nil, 0, false, errors.New("Invalid SQL Server browse filter.")
		}
		name := "term" + strconv.Itoa(index)
		args = append(args, sql.Named(name, filter.Value))
		predicates = append(predicates, "CHARINDEX(@"+name+",CONVERT(nvarchar(max),"+sqlServerIdentifier(filter.Column)+") COLLATE Latin1_General_100_CI_AS_SC)>0")
	}
	predicates, args, err := sqlServerAppendBrowseSearch(predicates, args, searchable, settings.Search)
	if err != nil {
		return "", nil, 0, false, err
	}
	sorted := make(map[string]bool, len(settings.Sorts))
	for _, sort := range settings.Sorts {
		typeID, exists := known[sort.Column]
		if !exists || sorted[sort.Column] || typeID == 34 || typeID == 35 || typeID == 99 {
			return "", nil, 0, false, errors.New("Invalid SQL Server browse sort.")
		}
		sorted[sort.Column] = true
		direction := " ASC"
		if sort.Descending {
			direction = " DESC"
		}
		order = append(order, "[cy_src]."+sqlServerIdentifier(sort.Column)+direction)
	}
	if keyed {
		for ordinal := 1; ordinal <= len(keys); ordinal++ {
			if name := keys[ordinal]; !sorted[name] {
				order = append(order, "[cy_src]."+sqlServerIdentifier(name)+" ASC")
			}
		}
	}
	statement := "SELECT "
	if !keyed {
		statement += fmt.Sprintf("TOP (%d) ", pageSize+1)
	}
	statement += strings.Join(selection, ",") + " FROM " + sqlServerIdentifier(item.Schema) + "." + sqlServerIdentifier(item.Name) + " AS [cy_src]"
	if len(predicates) != 0 {
		statement += " WHERE " + strings.Join(predicates, " AND ")
	}
	if len(order) != 0 {
		statement += " ORDER BY " + strings.Join(order, ",")
	}
	if keyed {
		statement += fmt.Sprintf(" OFFSET @row_offset ROWS FETCH NEXT %d ROWS ONLY", pageSize+1)
		args = append(args, sql.Named("row_offset", settings.Page*pageSize))
	}
	return statement, args, hidden, keyed, nil
}

func sqlServerAppendBrowseSearch(predicates []string, args []any, columns []string, search string) ([]string, []any, error) {
	if search == "" {
		return predicates, args, nil
	}
	if !validBrowseSearch(search) || len(columns) == 0 {
		return nil, nil, errors.New("Invalid SQL Server row search or no searchable columns.")
	}
	matches := make([]string, 0, len(columns))
	for _, name := range columns {
		matches = append(matches, "CHARINDEX(@row_search,CONVERT(nvarchar(max),[cy_src]."+sqlServerIdentifier(name)+") COLLATE Latin1_General_100_CI_AS_SC)>0")
	}
	return append(predicates, "("+strings.Join(matches, " OR ")+")"), append(args, sql.Named("row_search", search)), nil
}

func validSQLServerIdentifier(name string) bool {
	return validCatalogIdentifier(name) && len(utf16.Encode([]rune(name))) <= 128
}

func sqlServerIdentifier(name string) string {
	return "[" + strings.ReplaceAll(name, "]", "]]") + "]"
}

type sqlServerProjectionKind uint8

const (
	sqlServerProjectText sqlServerProjectionKind = iota + 1
	sqlServerProjectBinary
	sqlServerProjectRowVersion
	sqlServerProjectUUID
	sqlServerProjectScalar
)

var sqlServerProjectionKinds = map[int]sqlServerProjectionKind{
	35: sqlServerProjectText, 99: sqlServerProjectText, 167: sqlServerProjectText,
	175: sqlServerProjectText, 231: sqlServerProjectText, 239: sqlServerProjectText,
	34: sqlServerProjectBinary, 165: sqlServerProjectBinary, 173: sqlServerProjectBinary,
	189: sqlServerProjectRowVersion, sqlServerTypeUniqueIdentifier: sqlServerProjectUUID,
	40: sqlServerProjectScalar, 41: sqlServerProjectScalar, 42: sqlServerProjectScalar, 43: sqlServerProjectScalar,
	48: sqlServerProjectScalar, 52: sqlServerProjectScalar, 56: sqlServerProjectScalar, 58: sqlServerProjectScalar,
	59: sqlServerProjectScalar, 60: sqlServerProjectScalar, 61: sqlServerProjectScalar, 62: sqlServerProjectScalar,
	104: sqlServerProjectScalar, 106: sqlServerProjectScalar, 108: sqlServerProjectScalar, 122: sqlServerProjectScalar, 127: sqlServerProjectScalar,
}

var sqlServerProjectableColumn = func() string {
	ids := make([]string, 0, len(sqlServerProjectionKinds))
	for _, id := range slices.Sorted(maps.Keys(sqlServerProjectionKinds)) {
		ids = append(ids, strconv.Itoa(id))
	}
	return " AND c.system_type_id IN (" + strings.Join(ids, ",") + ")"
}()

func sqlServerProjection(column sqlServerColumn) string {
	return sqlServerProjectionAs(column, column.name)
}

func sqlServerProjectionAs(column sqlServerColumn, output string) string {
	name := sqlServerIdentifier(column.name)
	alias := " AS " + sqlServerIdentifier(output)
	switch sqlServerProjectionKinds[column.typeID] {
	case sqlServerProjectText:
		return "SUBSTRING(" + name + ",1,193)" + alias
	case sqlServerProjectBinary:
		return "CONVERT(varbinary(65),SUBSTRING(" + name + ",1,65))" + alias
	case sqlServerProjectRowVersion:
		return "CONVERT(binary(8)," + name + ")" + alias
	case sqlServerProjectUUID:
		return "CONVERT(char(36)," + name + ")" + alias
	case sqlServerProjectScalar:
		if output != column.name {
			return name + alias
		}
		return name
	default:
		return ""
	}
}

func sqlServerBinary(typeID int) bool {
	return typeID == 34 || typeID == 165 || typeID == 173 || typeID == 189
}
