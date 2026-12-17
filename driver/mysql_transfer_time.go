package main

import (
	"errors"
	"time"
)

var errMySQLExportTimeZone = errors.New("MySQL and MariaDB TIMESTAMP exports require a fixed session time zone, such as +00:00.")

const nativeExportTimeZoneExit = 24

// A server's SYSTEM time zone abbreviation does not establish a fixed offset.
// For example, GMT can describe a system that observes daylight saving time.
func mysqlFixedTransferZone(zone string) *time.Location {
	switch zone {
	case "UTC", "GMT", "Etc/UTC", "Etc/GMT":
		return time.UTC
	}
	const layout = "-07:00"
	parsed, err := time.Parse(layout, zone)
	if err != nil || parsed.Format(layout) != zone {
		return nil
	}
	_, seconds := parsed.Zone()
	if seconds < -14*3600 || seconds > 14*3600 {
		return nil
	}
	return time.FixedZone(zone, seconds)
}

type mysqlExportTime struct {
	zone *time.Location
}

func (clock *mysqlExportTime) timestamp(item any) (any, error) {
	if item == nil {
		return nil, nil
	}
	if clock.zone == nil {
		return nil, errMySQLExportTimeZone
	}
	var text string
	switch value := item.(type) {
	case []byte:
		text = string(value)
	case string:
		text = value
	default:
		return nil, errors.New("The server returned an unsupported TIMESTAMP value.")
	}
	instant, err := time.ParseInLocation(time.DateTime, text, clock.zone)
	if err != nil || instant.Year() == 0 {
		return nil, errors.New("The server returned an invalid TIMESTAMP value.")
	}
	return instant.UTC().Format(time.RFC3339Nano), nil
}
