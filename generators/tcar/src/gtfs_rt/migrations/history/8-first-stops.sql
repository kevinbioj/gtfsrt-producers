-- Le véhicule qui attendait au terminus n'était inscrit qu'une fois en route vers l'arrêt suivant : c'est
-- cet arrêt qu'on retenait comme premier. Son passage au terminus, daté avant qu'on l'inscrive, dit
-- qu'on l'y avait situé.
UPDATE course_vehicles AS v
SET first_stop_id = (SELECT c.origin_stop_id FROM courses c WHERE c.course_uid = v.course_uid)
WHERE EXISTS (
    SELECT 1 FROM courses c JOIN course_passages p USING (course_uid)
    WHERE c.course_uid = v.course_uid AND p.vehicle_id = v.vehicle_id
    AND p.stop_id = c.origin_stop_id AND p.passed_at <= v.first_seen_at
    AND v.first_stop_id IS NOT c.origin_stop_id
);
