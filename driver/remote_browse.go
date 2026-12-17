package main

import (
	"errors"
	"fmt"
	"strings"
	"unicode/utf8"
)

const maxBrowsePage = 1000000

type remoteBrowse struct {
	Filters []remoteBrowseFilter `json:"filters"`
	Sorts   []remoteBrowseSort   `json:"sorts"`
	Page    int                  `json:"page"`
	Search  string               `json:"search,omitempty"`
}

type remoteBrowseFilter struct {
	Column string `json:"column"`
	Value  string `json:"value"`
}

type remoteBrowseSort struct {
	Column     string `json:"column"`
	Descending bool   `json:"descending"`
}

func applyRemoteBrowse(req *request) error {
	settings := req.Browse
	if settings == nil {
		return nil
	}
	if req.Operation != "open-object" || req.Source.Engine != "postgres" && req.Source.Engine != "mysql" {
		return errors.New("Browse settings require opening a PostgreSQL or MySQL relation.")
	}
	if req.Filters != nil || req.Sorts != nil || req.Page != 0 {
		return errors.New("Supply either browse settings or the legacy filter, sort and page fields.")
	}
	if settings.Page < 0 || settings.Page > maxBrowsePage {
		return errors.New("Page number is out of range.")
	}
	if !validBrowseSearch(settings.Search) {
		return errors.New("Enter up to 256 UTF-8 bytes without NUL for row search.")
	}
	if len(settings.Filters) > dataFilterLimit {
		return errDataFilterLimit
	}
	if len(settings.Sorts) > dataSortLimit {
		return fmt.Errorf("Use up to %d sort columns.", dataSortLimit)
	}
	filters := make([]filter, 0, len(settings.Filters))
	for i, predicate := range settings.Filters {
		if !validBrowseColumnName(predicate.Column) || predicate.Value == "" || len(predicate.Value) > dataFilterTermLimit ||
			!utf8.ValidString(predicate.Value) || strings.ContainsRune(predicate.Value, 0) {
			return fmt.Errorf("Filter %d: choose a column and a value of 1–%d UTF-8 bytes without NUL.", i+1, dataFilterTermLimit)
		}
		filters = append(filters, filter{Column: predicate.Column, Operator: "contains", Term: predicate.Value})
	}
	sorts := make([]dataSort, 0, len(settings.Sorts))
	columns := make(map[string]bool, len(settings.Sorts))
	for i, sort := range settings.Sorts {
		if !validBrowseColumnName(sort.Column) || columns[sort.Column] {
			return fmt.Errorf("Sort %d: choose a column that is not already used for sorting.", i+1)
		}
		columns[sort.Column] = true
		direction := "asc"
		if sort.Descending {
			direction = "desc"
		}
		sorts = append(sorts, dataSort{Column: sort.Column, Direction: direction})
	}
	req.Filters, req.Sorts, req.Page, req.browseSearch = filters, sorts, settings.Page, settings.Search
	return nil
}

func validBrowseSearch(term string) bool {
	return len(term) <= dataFilterTermLimit && utf8.ValidString(term) && !strings.ContainsRune(term, 0)
}

func validBrowseColumnName(name string) bool {
	return name != "" && len(name) <= sqlIdentifierLimit && utf8.ValidString(name) && !strings.ContainsRune(name, 0)
}
